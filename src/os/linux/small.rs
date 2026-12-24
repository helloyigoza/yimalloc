//! `small` submodule.
#[allow(unused_imports)]
use super::*;

// --------------------------------------------------- SmallSegmentPool (32 x 64 KiB slices)

#[derive(Clone, Copy)]
pub(super) struct SmallSeg {
    pub(super) base: usize,
    pub(super) free_mask: u32,
    pub(super) dirty_mask: u32,
}

impl SmallSeg {
    pub(super) const EMPTY: Self = Self {
        base: 0,
        free_mask: 0,
        dirty_mask: 0,
    };
}

pub(super) struct SmallPool {
    pub(super) segs: MetaVec<SmallSeg>,
    pub(super) warm_dirty: usize,
    pub(super) avail_hint: usize,
}

unsafe impl Send for SmallPool {}

pub(super) static SMALL_POOL: ForkMutex<SmallPool> = ForkMutex::new(SmallPool {
    segs: MetaVec::new(SmallSeg::EMPTY),
    warm_dirty: 0,
    avail_hint: 0,
});

/// Binary search over segments sorted by `base`.
///
/// `segs` is kept in ascending `base` order (`insert_at` / `remove`), so a
/// free only costs O(log n) instead of scanning every live segment. The old
/// linear scan made page frees O(n) and dominated large heaps.
pub(super) fn find_small_seg(pool: &SmallPool, seg_base: usize) -> Option<usize> {
    let mut lo = 0usize;
    let mut hi = pool.segs.len;
    while lo < hi {
        let mid = (lo + hi) / 2;
        match pool.segs.get(mid).base.cmp(&seg_base) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return Some(mid),
        }
    }
    None
}

/// Position at which a segment with `base` must be inserted to keep `segs`
/// sorted (also the position of an existing equal base).
pub(super) fn small_insert_pos(pool: &SmallPool, base: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = pool.segs.len;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if pool.segs.get(mid).base < base {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(crate) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_alloc();
    maybe_decay_huge_cache::<P>();
    let mut pool = lock(&SMALL_POOL);
    let len = pool.segs.len;
    // 1) Prefer already-faulted dirty free slice (0 page faults, 0 syscalls).
    if pool.warm_dirty > 0 && len > 0 {
        let start = pool.avail_hint % len;
        for offset in 0..len {
            let i = (start + offset) % len;
            let seg = pool.segs.get_mut(i);
            let dirty = seg.free_mask & seg.dirty_mask;
            if dirty != 0 {
                let slice = dirty.trailing_zeros() as usize;
                let bit = 1u32 << slice;
                seg.free_mask &= !bit;
                seg.dirty_mask &= !bit;
                let base = seg.base;
                pool.warm_dirty -= 1;
                pool.avail_hint = i;
                return (base + slice * PAGE_SIZE) as *mut u8;
            }
        }
    }
    // 2) Take clean free slice starting at `avail_hint` to skip full segments in O(1).
    if len > 0 {
        let start = pool.avail_hint % len;
        for offset in 0..len {
            let i = (start + offset) % len;
            let seg = pool.segs.get_mut(i);
            if seg.free_mask != 0 {
                let slice = seg.free_mask.trailing_zeros() as usize;
                let bit = 1u32 << slice;
                seg.free_mask &= !bit;
                let addr = seg.base + slice * PAGE_SIZE;
                pool.avail_hint = i;
                return addr as *mut u8;
            }
        }
    }
    // 3) Map a new 2 MiB-aligned segment.
    let mut mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
    if mem.is_null() {
        drop(pool);
        if purge_cached_va_on_oom() {
            mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
        }
        if mem.is_null() {
            return null_mut();
        }
        pool = lock(&SMALL_POOL);
    }
    // Refuse THP for the segment: one touched 64 KiB slice must not pull in
    // a 2 MiB huge page that inflates idle RSS. Best-effort hint.
    advise_nohugepage(mem, SEG_SIZE);
    let seg_base = mem as usize;
    if !set_seg_bitmap(seg_base, SEG_TAG_SMALL) {
        unsafe { raw_munmap(mem, SEG_SIZE) };
        return null_mut();
    }
    // Keep `segs` sorted by `base` so `find_small_seg` can binary search.
    // Slice 0 stores `[PageFull; 32]` out-of-line metadata; slices 1..32
    // are user-allocatable pages (`SMALL_USER_MASK`), starting by handing
    // out slice 1.
    let pos = small_insert_pos(&pool, seg_base);
    if pool.segs.insert_at(
        pos,
        SmallSeg {
            base: seg_base,
            free_mask: SMALL_USER_MASK & !(1u32 << 1),
            dirty_mask: 0,
        },
    ) {
        pool.avail_hint = pos;
    } else {
        let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
        unsafe { raw_munmap(mem, SEG_SIZE) };
        return null_mut();
    }
    unsafe { mem.add(PAGE_SIZE) }
}

pub(crate) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_free();
    let addr = ptr as usize;
    let seg_base = addr & !(SEG_SIZE - 1);
    let slice = (addr - seg_base) / PAGE_SIZE;
    if slice == 0 || slice >= 32 {
        return;
    }
    let bit = 1u32 << slice;

    {
        let mut pool = lock(&SMALL_POOL);
        if let Some(i) = find_small_seg(&pool, seg_base) {
            let segs_len = pool.segs.len;
            let will_be_full = {
                let seg = pool.segs.get(i);
                (seg.free_mask | bit) == SMALL_USER_MASK
            };
            // Keep at most one fully empty segment resident, matching the
            // cold path below. The two paths used to disagree (>2 here,
            // >1 below), so whether a segment was unmapped depended on
            // which path freed its last slice.
            if will_be_full && segs_len > 1 {
                let dirty_count = pool.segs.get(i).dirty_mask.count_ones() as usize;
                pool.warm_dirty -= dirty_count;
                // Order-preserving removal: `segs` must stay sorted by base.
                pool.segs.remove(i);
                if pool.avail_hint >= pool.segs.len {
                    pool.avail_hint = 0;
                }
                let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                drop(pool);
                unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                return;
            }
            if pool.warm_dirty < <P as AllocPolicy>::MAX_WARM_SMALL_SLICES {
                let seg = pool.segs.get_mut(i);
                seg.free_mask |= bit;
                seg.dirty_mask |= bit;
                pool.warm_dirty += 1;
                pool.avail_hint = i;
                return;
            }
        }
    }

    // Decommit physical backing outside lock before returning the slice to `free_mask`.
    // A 64 KiB slice spans whole kernel pages at every supported page size.
    madvise_safe(ptr as usize, PAGE_SIZE);

    let mut unmap_seg = 0usize;
    {
        let mut pool = lock(&SMALL_POOL);
        if let Some(i) = find_small_seg(&pool, seg_base) {
            let segs_len = pool.segs.len;
            let (full_free, dirty_count) = {
                let seg = pool.segs.get_mut(i);
                seg.free_mask |= bit;
                seg.dirty_mask &= !bit;
                (
                    seg.free_mask == SMALL_USER_MASK,
                    seg.dirty_mask.count_ones() as usize,
                )
            };
            if full_free && segs_len > 1 {
                pool.warm_dirty -= dirty_count;
                // Order-preserving removal: `segs` must stay sorted by base.
                pool.segs.remove(i);
                if pool.avail_hint >= pool.segs.len {
                    pool.avail_hint = 0;
                }
                let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                unmap_seg = seg_base;
            } else {
                pool.avail_hint = i;
            }
        }
    }
    if unmap_seg != 0 {
        unsafe { raw_munmap(unmap_seg as *mut u8, SEG_SIZE) };
    }
}
