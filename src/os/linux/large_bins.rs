//! `large_bins` submodule.
#[allow(unused_imports)]
use super::*;

// --------------------------------------------------- LargeBins + LargeSegmentPool

/// Canonical size for a request above `16 KiB` that is served from the
/// large-object path. Mirrors `big_sys_layout` in `src/lib.rs`: two
/// sub-buckets per power of two, exact powers of two unchanged, sizes above
/// `1 MiB` left alone. Keeping the two formulas identical is what lets bins,
/// granule counts and the `Layout` handed to `big_dealloc` agree.
pub(crate) const fn canonical_large_size(size: usize) -> usize {
    if size > 16384 && size <= 1024 * 1024 {
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 1);
        (size + step - 1) & !(step - 1)
    } else {
        size
    }
}

/// Canonical size held by large bin `idx`, inverse ring of
/// [`large_bucket_index`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const fn bin_canonical_size(idx: usize) -> usize {
    let b = 14 + idx / 2;
    let half = 1usize << (b - 1);
    if idx % 2 == 0 {
        3 * half
    } else {
        4 * half
    }
}

#[inline]
pub(crate) fn large_bucket_index(size: usize) -> Option<usize> {
    if size <= 16384 || size > LARGE_POOL_MAX {
        return None;
    }
    let bits = (usize::BITS - 1 - (size - 1).leading_zeros()) as usize; // 14..=19
    let half = 1usize << (bits - 1);
    let sub = usize::from(size > (half * 3));
    // sizes in (16K..32K]: bits=14, half=8192 -> 24K (sub=0) or 32K (sub=1)
    let idx = (bits - 14) * 2 + sub;
    if idx < LARGE_BINS {
        Some(idx)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
pub(super) struct LargeBin {
    pub(super) head: usize, // intrusive word-0 stack of free blocks
    pub(super) count: usize,
}

#[repr(align(64))]
pub(super) struct PaddedLargeBin(pub(super) ForkMutex<LargeBin>);

pub(super) static LARGE_BINS_ARR: [PaddedLargeBin; LARGE_BINS] =
    [const { PaddedLargeBin(ForkMutex::new(LargeBin { head: 0, count: 0 })) }; LARGE_BINS];
pub(super) static LARGE_BIN_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub(super) fn try_reserve_bin_bytes<P: AllocPolicy>(bytes: usize) -> bool {
    let mut cur = LARGE_BIN_TOTAL_BYTES.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_add(bytes);
        if next > <P as AllocPolicy>::LARGE_BIN_MAX_BYTES {
            return false;
        }
        match LARGE_BIN_TOTAL_BYTES.compare_exchange_weak(
            cur,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct LargeSeg {
    pub(super) base: usize,
    pub(super) free_count: u16,
    pub(super) free_bits: [u64; BITMAP_WORDS],
    pub(super) dirty_bits: [u64; BITMAP_WORDS],
}

impl LargeSeg {
    pub(super) const EMPTY: Self = Self {
        base: 0,
        free_count: 0,
        free_bits: [0; BITMAP_WORDS],
        dirty_bits: [0; BITMAP_WORDS],
    };
}

pub(super) struct LargePool {
    pub(super) segs: MetaVec<LargeSeg>,
    pub(super) free_counts: MetaVec<u16>,
    pub(super) max_runs: MetaVec<u16>,
    pub(super) empty_segs: usize,
    pub(super) warm_dirty: usize,
    pub(super) avail_hint: usize,
}

impl LargePool {
    pub(super) fn insert_seg(&mut self, pos: usize, seg: LargeSeg) -> bool {
        let fc = seg.free_count;
        if !self.segs.insert_at(pos, seg) {
            return false;
        }
        if !self.free_counts.insert_at(pos, fc) {
            self.segs.remove(pos);
            return false;
        }
        if !self.max_runs.insert_at(pos, fc) {
            self.free_counts.remove(pos);
            self.segs.remove(pos);
            return false;
        }
        true
    }

    pub(super) fn remove_seg(&mut self, i: usize) {
        self.segs.remove(i);
        self.free_counts.remove(i);
        self.max_runs.remove(i);
    }
}

unsafe impl Send for LargePool {}

pub(super) static LARGE_POOL: ForkMutex<LargePool> = ForkMutex::new(LargePool {
    segs: MetaVec::new(LargeSeg::EMPTY),
    free_counts: MetaVec::new(0),
    max_runs: MetaVec::new(0),
    empty_segs: 0,
    warm_dirty: 0,
    avail_hint: 0,
});

/// Position at which a large segment with `base` must be inserted to keep
/// `segs` sorted by base (also the position of an existing equal base).
pub(super) fn large_insert_pos(pool: &LargePool, base: usize) -> usize {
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

/// Binary search over large segments sorted by `base`.
pub(super) fn find_large_seg(pool: &LargePool, seg_base: usize) -> Option<usize> {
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
