//! `api` submodule.
#[allow(unused_imports)]
use super::*;

/// Default-profile module-level fast wrappers used by `c-abi` and unit tests.
#[inline(always)]
pub(crate) unsafe fn alloc_small(size: usize, c: usize) -> *mut u8 {
    yimalloc_tc::with_tc(|t| unsafe { alloc_small_for(t, size, c) })
}

#[inline(always)]
pub(crate) unsafe fn dealloc_small(ptr: *mut u8, size: usize, c: usize) {
    yimalloc_tc::with_tc(|t| unsafe { dealloc_small_for(t, ptr, size, c) })
}

#[cfg(test)]
pub(crate) fn large_cache_push(ptr: *mut u8, size: usize, align: usize) -> bool {
    yimalloc_tc::with_tc(|t| large_cache_push_for(t, size, align, ptr))
}

#[cfg(test)]
pub(crate) fn check_tcache_accounting() {
    yimalloc_tc::with_tc(|t| {
        // SAFETY: current thread's cache; single-threaded test use.
        let tc = unsafe { &*t };
        assert!(tc.state == ARMED, "accounting check on a non-ARMED tcache");
        assert_mask_invariants(tc);
        let mut expected_armed = 0usize;
        for c in 0..SMALL_CLASSES {
            let b = batch(c);
            let bin = &tc.bins[c];
            if bin.epoch == 0 {
                assert_eq!(bin.head, 0, "disarmed bin {c} has non-empty head");
                assert_eq!(bin.space, 0, "disarmed bin {c} has non-zero space");
            } else {
                assert!((bin.space as usize) <= b);
                let actual = unsafe { chain_blocks(bin.head) };
                assert_eq!(actual, b - bin.space as usize);
                expected_armed += b * class_size(c);
            }
            if tc.spares[c] != 0 {
                let spare_n = unsafe { chain_blocks(tc.spares[c]) };
                assert_eq!(spare_n, b);
                expected_armed += b * class_size(c);
            }
        }
        assert_eq!(expected_armed, tc.armed_bytes);
        let mut large_bytes = 0usize;
        for slot in &tc.large[..tc.large_slots] {
            large_bytes += slot.size;
        }
        assert_eq!(large_bytes, tc.large_bytes);
    });
}

/// Bytes retained in the calling thread's registered profile caches. Iterates
/// only cold-registered hook slots so unused profiles' `TC` is never referenced.
pub(crate) fn cached_bytes_current_thread() -> usize {
    let mut bytes = 0usize;
    for_each_registered_hook(|h| {
        bytes = bytes.saturating_add((h.cached_bytes)());
    });
    bytes
}

/// `purge()` central stage routed to registered profile policies (or default
/// `Yimalloc` when no profile cache has been armed yet).
pub(crate) fn purge_central_active() -> usize {
    let mut freed = 0usize;
    let mut any = false;
    for_each_registered_hook(|h| {
        any = true;
        freed = freed.saturating_add((h.purge_central)());
    });
    if !any {
        freed = purge_central();
    }
    freed
}

/// Active-policy `purge_large_bins` used by `purge()` and the OOM reclaim path.
/// Calls registered profile hooks (or default `Yimalloc` when none registered).
pub(crate) fn active_purge_large_bins() -> usize {
    let mut freed = 0usize;
    let mut any = false;
    for_each_registered_hook(|h| {
        any = true;
        freed = freed.saturating_add((h.purge_large_bins)());
    });
    if !any {
        freed = os::purge_large_bins_for::<crate::Yimalloc>();
    }
    freed
}

#[cfg(feature = "hardening-light")]
pub(super) unsafe fn fork_rekey_all_tcaches(old: usize, new: usize) {
    for_each_registered_hook(|h| {
        // SAFETY: single-threaded fork child; rekeys only registered profiles' TCs.
        unsafe { (h.fork_rekey)(old, new) };
    });
}

/// Normal tcache bin insertion WITHOUT stats accounting (used when a free
/// block is not retained by quarantine after `stats::note_dealloc` already ran).
#[cfg(feature = "hardening-quarantine")]
#[inline(always)]
pub(super) unsafe fn push_bin_free_no_stats(t: *mut Tcache, ptr: *mut u8, c: usize) {
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    unsafe { set_next(ptr as usize, bin.head) };
    bin.head = ptr as usize;
    let (next_space, underflow) = bin.space.overflowing_sub(1);
    bin.space = next_space;
    if underflow {
        #[cfg(feature = "profile")]
        crate::profile::note_dealloc_overflow();
        unsafe { flush_slow(t, c) };
    }
}
