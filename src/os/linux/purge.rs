//! `purge` submodule.
#[allow(unused_imports)]
use super::*;

/// Reclaim cached virtual segments/extents on OOM before failing `mmap`.
///
/// Called only after the caller has dropped every pool lock; each helper
/// takes its own lock and releases it before the next, so no lock order is
/// inverted and `CENTRAL[c]` (possibly held by `alloc_small_page`) is never
/// touched here.
pub(super) fn purge_cached_va_on_oom() -> bool {
    #[cfg(feature = "profile")]
    crate::profile::note_oom_purge();
    let mut freed = purge_huge_cache() != 0;
    if crate::active_purge_large_bins() != 0 {
        freed = true;
    }
    if drain_empty_large_segs(true) {
        freed = true;
    }
    if drain_empty_small_segs(true) {
        freed = true;
    }
    freed
}

/// `MADV_DONTNEED` every warm (free and dirty) pool slice/granule and
/// return the number of bytes advised.
///
/// Runs completely outside `SMALL_POOL` / `LARGE_POOL` locks during
/// `MADV_DONTNEED` by temporarily claiming the slices/granules under lock,
/// and coalesces contiguous free dirty ranges into single `madvise` syscalls.
pub(crate) fn purge_warm_pools() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_warm_call();
    drain_small_dirty_pages() + drain_large_dirty_pages(0) + purge_huge_cache()
}

/// Release every block retained in per-bucket `LARGE_BINS_ARR` through the
/// normal large-pool free path; returns the number of bytes released.
///
/// Lock order: each `LARGE_BINS_ARR[idx]` lock is dropped before
/// `large_pool_free` takes `LARGE_POOL`; runtime order is never inverted.
pub(crate) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_large_bin_call();
    let mut drained = [(0usize, 0usize); LARGE_BINS]; // (head, count)
    let mut bytes = 0usize;
    for idx in 0..LARGE_BINS {
        let mut bin = lock(&LARGE_BINS_ARR[idx].0);
        drained[idx] = (bin.head, bin.count);
        let bin_bytes = bin.count * bin_canonical_size(idx);
        *bin = LargeBin { head: 0, count: 0 };
        if bin_bytes != 0 {
            LARGE_BIN_TOTAL_BYTES.fetch_sub(bin_bytes, Ordering::AcqRel);
            bytes = bytes.saturating_add(bin_bytes);
        }
    }
    for (idx, &(mut node, _count)) in drained.iter().enumerate() {
        let granules = align_up(bin_canonical_size(idx), OS_PAGE) / OS_PAGE;
        while node != 0 {
            // SAFETY: a bin node is a free block whose first word is the
            // intrusive `next` link; read it before release makes it unmap-eligible.
            let next = unsafe { *(node as *const usize) };
            // SAFETY: the node was exclusively owned by the drained bin.
            large_pool_free_for::<P>(node as *mut u8, granules);
            node = next;
        }
    }
    bytes
}

#[cfg(test)]
pub(super) unsafe fn big_alloc(layout: Layout) -> *mut u8 {
    unsafe { big_alloc_for::<crate::Yimalloc>(layout) }
}

#[cfg(test)]
#[cfg_attr(feature = "hardening", allow(dead_code))]
pub(super) unsafe fn big_dealloc(ptr: *mut u8, layout: Layout) {
    unsafe { big_dealloc_for::<crate::Yimalloc>(ptr, layout) }
}

#[cfg(test)]
pub(super) fn large_pool_free(ptr: *mut u8, granules: usize) {
    large_pool_free_for::<crate::Yimalloc>(ptr, granules)
}

#[cfg(test)]
#[cfg_attr(feature = "hardening", allow(dead_code))]
pub(super) fn purge_large_bins() -> usize {
    purge_large_bins_for::<crate::Yimalloc>()
}
