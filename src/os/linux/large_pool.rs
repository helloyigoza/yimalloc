//! `large_pool` submodule.
#[allow(unused_imports)]
use super::*;

#[inline]
pub(super) fn bit_test(words: &[u64; BITMAP_WORDS], bit_idx: usize) -> bool {
    (words[bit_idx >> 6] & (1u64 << (bit_idx & 63))) != 0
}

/// Fast word-level scan for `count` contiguous `1` bits in `free`.
pub(super) fn find_contiguous_run(free: &[u64; BITMAP_WORDS], count: usize) -> Option<usize> {
    let mut run_start = 0usize;
    let mut run_len = 0usize;
    let mut word_idx = 0usize;
    while word_idx < BITMAP_WORDS {
        let mut w = free[word_idx];
        if w == 0 {
            run_len = 0;
            word_idx += 1;
            run_start = word_idx * 64;
            continue;
        }
        if w == u64::MAX {
            if run_len == 0 {
                run_start = word_idx * 64;
            }
            run_len += 64;
            if run_len >= count {
                return Some(run_start);
            }
            word_idx += 1;
            continue;
        }
        // If continuing a run from the previous word, count trailing ones at bit 0.
        if run_len > 0 {
            let lead_ones = (!w).trailing_zeros() as usize;
            if run_len + lead_ones >= count {
                return Some(run_start);
            }
            if lead_ones == 64 {
                run_len += 64;
                word_idx += 1;
                continue;
            }
            run_len = 0;
        }
        let mut pos = 0usize;
        while pos < 64 {
            let skip0 = w.trailing_zeros() as usize;
            pos += skip0;
            if pos >= 64 {
                break;
            }
            w >>= skip0;
            let ones = (!w).trailing_zeros() as usize;
            if ones >= count {
                return Some(word_idx * 64 + pos);
            }
            if pos + ones == 64 {
                run_start = word_idx * 64 + pos;
                run_len = ones;
                break;
            }
            pos += ones;
            w >>= ones;
        }
        word_idx += 1;
    }
    None
}

pub(super) fn clear_bits(words: &mut [u64; BITMAP_WORDS], start: usize, count: usize) {
    for idx in start..(start + count) {
        words[idx >> 6] &= !(1u64 << (idx & 63));
    }
}

pub(super) fn set_bits(words: &mut [u64; BITMAP_WORDS], start: usize, count: usize) {
    for idx in start..(start + count) {
        words[idx >> 6] |= 1u64 << (idx & 63);
    }
}

pub(super) fn claim_run(
    seg: &mut LargeSeg,
    start: usize,
    count: usize,
    warm_dirty: &mut usize,
) -> bool {
    let mut had_dirty = false;
    for idx in start..(start + count) {
        let w = idx >> 6;
        let m = 1u64 << (idx & 63);
        seg.free_bits[w] &= !m;
        if (seg.dirty_bits[w] & m) != 0 {
            had_dirty = true;
            seg.dirty_bits[w] &= !m;
            *warm_dirty -= 1;
        }
    }
    seg.free_count -= count as u16;
    had_dirty
}

pub(super) fn large_pool_alloc(granules: usize, zeroed: bool, zero_len: usize) -> *mut u8 {
    let (ptr, needs_zero) = {
        let mut pool = lock(&LARGE_POOL);
        let len = pool.segs.len;
        let mut found: Option<(*mut u8, bool)> = None;
        if len > 0 {
            let hint = pool.avail_hint % len;
            for off in 0..len {
                let i = (hint + off) % len;
                if (*pool.max_runs.get(i) as usize) < granules {
                    continue;
                }
                if let Some(start) = find_contiguous_run(&pool.segs.get(i).free_bits, granules) {
                    let base = pool.segs.get(i).base;
                    let LargePool {
                        segs,
                        free_counts,
                        max_runs,
                        empty_segs,
                        warm_dirty,
                        avail_hint,
                    } = &mut *pool;
                    let was_full =
                        *free_counts.get(i) as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
                    let had_dirty = claim_run(segs.get_mut(i), start, granules, warm_dirty);
                    let fc = segs.get(i).free_count;
                    *free_counts.get_mut(i) = fc;
                    if *max_runs.get(i) > fc {
                        *max_runs.get_mut(i) = fc;
                    }
                    if was_full {
                        *empty_segs -= 1;
                    }
                    *avail_hint = i;
                    // `start * OS_PAGE` is a logical granule offset.
                    found = Some(((base + start * OS_PAGE) as *mut u8, had_dirty));
                    break;
                } else {
                    *pool.max_runs.get_mut(i) = (granules - 1) as u16;
                }
            }
        }
        if let Some(res) = found {
            res
        } else {
            let mut mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
            if mem.is_null() {
                drop(pool);
                if purge_cached_va_on_oom() {
                    mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
                }
                if mem.is_null() {
                    return null_mut();
                }
                pool = lock(&LARGE_POOL);
            }
            // Same THP trade-off as the small-segment path: a single live
            // granule must not keep a whole 2 MiB huge page resident.
            advise_nohugepage(mem, SEG_SIZE);
            let seg_base = mem as usize;
            if !set_seg_bitmap(seg_base, SEG_TAG_LARGE) {
                unsafe { raw_munmap(mem, SEG_SIZE) };
                return null_mut();
            }
            let mut seg = LargeSeg {
                base: seg_base,
                free_count: (GRANULES_PER_SEG - LARGE_META_GRANULES - granules) as u16,
                free_bits: [u64::MAX; BITMAP_WORDS],
                dirty_bits: [0; BITMAP_WORDS],
            };
            clear_bits(&mut seg.free_bits, 0, LARGE_META_GRANULES + granules);
            // Keep `segs` sorted by `base` so `find_large_seg` can binary
            // search instead of scanning every live segment.
            let pos = large_insert_pos(&pool, seg.base);
            if pool.insert_seg(pos, seg) {
                pool.avail_hint = pos;
            } else {
                let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                unsafe { raw_munmap(mem, SEG_SIZE) };
                return null_mut();
            }
            (unsafe { mem.add(LARGE_META_GRANULES * OS_PAGE) }, false)
        }
    };
    if zeroed && needs_zero {
        let zlen = zero_len.min(granules * OS_PAGE);
        if zlen != 0 {
            // SAFETY: freshly claimed exclusive span within `[ptr, ptr + granules * OS_PAGE)`.
            unsafe { core::ptr::write_bytes(ptr, 0, zlen) };
        }
    }
    ptr
}

/// Granule run of a freed block that a page-rounded `MADV_DONTNEED`
/// (span `[adv_start, adv_end)`) actually covered.
///
/// Only these granules may lose their dirty bit: a granule left resident
/// because it shares a 16/64 KiB kernel page with a live neighbour must stay
/// dirty, otherwise a later `alloc_zeroed` would trust stale bytes.
///
/// The `/ OS_PAGE` divisions here are pure granule-index bookkeeping (both
/// bounds are 4 KiB-granule offsets), not kernel-page reasoning.
#[inline]
pub(super) fn advised_granules(
    seg_base: usize,
    start: usize,
    granules: usize,
    span: (usize, usize),
) -> (usize, usize) {
    let (adv_start, adv_end) = span;
    if adv_end <= adv_start {
        return (start, 0);
    }
    let first = (adv_start - seg_base) / OS_PAGE;
    let count = (adv_end - adv_start) / OS_PAGE;
    debug_assert!(first >= start && first + count <= start + granules);
    (first, count)
}

/// Mark `granules` free and set their dirty bits, except for the
/// `[clean_start, clean_start + clean_len)` sub-run whose backing was just
/// decommitted (and therefore reads back as zero). Returns the number of
/// granules that became dirty but were NOT decommitted, for `warm_dirty`
/// accounting.
///
/// Used only on the regenerating paths (a freed block or a released tail),
/// where "dirty" means "may hold stale non-zero bytes".
pub(super) fn free_run(
    seg: &mut LargeSeg,
    start: usize,
    granules: usize,
    clean_start: usize,
    clean_len: usize,
) -> usize {
    set_bits(&mut seg.free_bits, start, granules);
    set_bits(&mut seg.dirty_bits, start, granules);
    clear_bits(&mut seg.dirty_bits, clean_start, clean_len);
    seg.free_count += granules as u16;
    granules - clean_len
}

pub(super) fn large_pool_free_for<P: AllocPolicy>(ptr: *mut u8, granules: usize) {
    let addr = ptr as usize;
    let seg_base = addr & !(SEG_SIZE - 1);
    let start = (addr - seg_base) / OS_PAGE;
    #[cfg(feature = "c-abi")]
    if start < LARGE_META_GRANULES {
        return;
    }
    if start + granules > GRANULES_PER_SEG {
        return;
    }
    let mut need_sweep = false;

    {
        let mut pool = lock(&LARGE_POOL);
        if let Some(i) = find_large_seg(&pool, seg_base) {
            let segs_len = pool.segs.len;
            let will_be_full = (*pool.free_counts.get(i) as usize + granules)
                == (GRANULES_PER_SEG - LARGE_META_GRANULES);
            // Keep up to MAX_EMPTY_LARGE_SEGS full-free segments cached so
            // mixed-size churn avoids tearing down & remapping 2 MiB VMAs.
            if will_be_full && pool.empty_segs >= MAX_EMPTY_LARGE_SEGS && segs_len > 1 {
                let mut dirty = 0usize;
                for &w in &pool.segs.get(i).dirty_bits {
                    dirty += w.count_ones() as usize;
                }
                pool.warm_dirty -= dirty;
                // Order-preserving removal: `segs`, `free_counts`, `max_runs` stay lockstep.
                pool.remove_seg(i);
                if pool.avail_hint >= pool.segs.len {
                    pool.avail_hint = 0;
                }
                let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                drop(pool);
                unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                return;
            }
            let span = madvise_span(ptr as usize, granules * OS_PAGE);
            // Fast warm return if within budget, OR if the block itself spans
            // strictly less than one kernel page (`span` is empty: defer
            // advice to the whole-kernel-page sweep below so sub-page blocks
            // do not inflate `warm_dirty` without bound on 16K/64K kernels).
            if pool.warm_dirty + granules <= <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                || span.1 <= span.0
            {
                let over_budget =
                    pool.warm_dirty + granules > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES;
                let fc = {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, start, granules);
                    set_bits(&mut seg.dirty_bits, start, granules);
                    seg.free_count += granules as u16;
                    seg.free_count
                };
                *pool.free_counts.get_mut(i) = fc;
                *pool.max_runs.get_mut(i) = fc;
                if will_be_full {
                    pool.empty_segs += 1;
                }
                pool.warm_dirty += granules;
                pool.avail_hint = i;
                if !over_budget {
                    return;
                }
                need_sweep = true;
            }
        } else {
            return;
        }
    }

    if need_sweep {
        let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
        return;
    }
    // Check again if we fell through because `warm_dirty` exceeded budget and
    // `span` covers at least one kernel page.
    let span = madvise_span(ptr as usize, granules * OS_PAGE);
    if span.1 > span.0 {
        let clean = if advise_span(span) != 0 { span } else { (0, 0) };
        let (clean_start, clean_len) = advised_granules(seg_base, start, granules, clean);
        let mut unmap_seg = 0usize;
        let mut extra_sweep = false;
        {
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let will_be_full = (*pool.free_counts.get(i) as usize + granules)
                    == GRANULES_PER_SEG - LARGE_META_GRANULES;
                if will_be_full && pool.empty_segs >= MAX_EMPTY_LARGE_SEGS && segs_len > 1 {
                    // Whole segment is being unmapped: subtract only the
                    // dirty granules already accounted in `warm_dirty` and
                    // drop the segment without regenerating its bits. Adding
                    // `warm_delta` and then subtracting it in one step was
                    // the cold-path warm_dirty underflow.
                    let mut dirty = 0usize;
                    for &w in &pool.segs.get(i).dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    pool.warm_dirty -= dirty;
                    pool.remove_seg(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                    unmap_seg = seg_base;
                } else {
                    let (fc, warm_delta) = {
                        let seg = pool.segs.get_mut(i);
                        let warm_delta = free_run(seg, start, granules, clean_start, clean_len);
                        (seg.free_count, warm_delta)
                    };
                    *pool.free_counts.get_mut(i) = fc;
                    *pool.max_runs.get_mut(i) = fc;
                    if will_be_full {
                        pool.empty_segs += 1;
                    }
                    // Granules left resident because they share a kernel page
                    // with a live neighbour became warm-dirty without advice.
                    pool.warm_dirty += warm_delta;
                    pool.avail_hint = i;
                    if warm_delta > 0
                        && pool.warm_dirty > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                    {
                        extra_sweep = true;
                    }
                }
            }
        }
        if unmap_seg != 0 {
            unsafe { raw_munmap(unmap_seg as *mut u8, SEG_SIZE) };
        }
        if extra_sweep {
            let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
        }
    }
}
