//! `hot` submodule.
#[allow(unused_imports)]
use super::*;

#[inline(always)]
pub(crate) unsafe fn hardening_mark_alloc(addr: usize, c: usize) {
    #[cfg(feature = "hardening-light")]
    {
        let (word, bit) = unsafe { hardening_alloc_bit(addr, c) };
        let old = word.fetch_or(bit, core::sync::atomic::Ordering::Acquire);
        assert_eq!(
            old & bit,
            0,
            "yimalloc hardening: corrupted or aliased block allocation"
        );
    }
    #[cfg(feature = "hardening")]
    {
        let bsize = class_size(c);
        if bsize > 16 {
            unsafe { check_uaf_poison(addr, bsize) };
        }
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        let _ = (addr, c);
    }
}

/// Allocate one block of class `c` from this thread's tcache at `t`.
///
/// # Safety
/// `t` is this thread's live `Tcache` cell and `c < SMALL_CLASSES`.
#[inline(always)]
pub(super) unsafe fn alloc_small_for(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    debug_assert!(c < SMALL_CLASSES);
    // SAFETY: `t` is this thread's cache; no other reference to it is live.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    let head = bin.head;
    if head != 0 {
        // SAFETY: cached blocks are free and store their successor in word 0.
        bin.head = unsafe { next_of(head) };
        bin.space += 1;
        unsafe { hardening_mark_alloc(head, c) };
        stats::note_alloc(size);
        return head as *mut u8;
    }
    // SAFETY: same preconditions.
    unsafe { alloc_slow(t, size, c) }
}

/// Free a block of class `c` into this thread's tcache at `t`.
///
/// # Safety
/// `ptr` is a live block of class `c` produced by this module and `t` is this
/// thread's live `Tcache` cell.
#[inline(always)]
pub(super) unsafe fn dealloc_small_for(t: *mut Tcache, ptr: *mut u8, size: usize, c: usize) {
    debug_assert!(c < SMALL_CLASSES);
    #[cfg(any(debug_assertions, feature = "hardening-light"))]
    debug_check(ptr, c);
    #[cfg(feature = "hardening-light")]
    unsafe {
        let (word, bit) = hardening_alloc_bit(ptr as usize, c);
        let old = word.fetch_and(!bit, core::sync::atomic::Ordering::Release);
        assert_ne!(old & bit, 0, "yimalloc hardening: double-free");
    }
    #[cfg(feature = "hardening")]
    unsafe {
        let bsize = class_size(c);
        if bsize > 16 {
            fill_uaf_poison(ptr as usize, bsize);
        }
    }
    // SAFETY: `t` is this thread's cache.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    // Debug-only best-effort double-free detection (see pre-unification notes).
    #[cfg(all(debug_assertions, not(feature = "hardening-light")))]
    {
        let mut node = bin.head;
        let mut steps = 0usize;
        let cap = tc.params.caps[c] as usize;
        while node != 0 && steps <= cap {
            assert_ne!(
                node, ptr as usize,
                "classical double free (block already on this thread's free list)"
            );
            // SAFETY: cached blocks are free blocks linked through word 0.
            node = unsafe { next_of(node) };
            steps += 1;
        }
    }
    // Stats are accounted exactly once at API free time, BEFORE quarantine defer.
    stats::note_dealloc(size);
    #[cfg(feature = "hardening-quarantine")]
    {
        let _ = (&bin, size);
        let stride = class_size(c);
        if quarantine_defer(ptr, stride, c) {
            // Quarantined payload must stay pure `0xDF` (word 0 not overwritten).
            return;
        }
        // SAFETY: `t` is this thread's cache and `ptr` was not deferred.
        unsafe { push_bin_free_no_stats(t, ptr, c) }
    }
    #[cfg(not(feature = "hardening-quarantine"))]
    {
        let _ = size;
        // SAFETY: the block is being freed; word 0 becomes our intrusive link.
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
}

#[cold]
#[inline(never)]
pub(super) unsafe fn alloc_slow(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    let p = unsafe { alloc_slow_inner(t, size, c) };
    if unsafe { (*t).armed_bytes } > unsafe { (*t).params.bin_budget } {
        unsafe { flush_coldest(t, c) };
    }
    p
}

#[cold]
#[inline(never)]
pub(super) unsafe fn alloc_slow_inner(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_alloc_slow();
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t, (*t).arm_exit_guard) };
    }
    let tc = unsafe { &mut *t };
    let params = tc.params;
    let b = batch_p(params, c);
    let cap_bytes = b * class_size(c);
    let bit = 1u64 << c;
    let spare = tc.spares[c];
    if spare != 0 {
        tc.spares[c] = 0;
        tc.spare_mask &= !bit;
        let epoch = next_epoch(tc);
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        if bin.epoch != 0 {
            // Spare batch moved into the already-armed bin slot, freeing one
            // `batch(c)` unit of reserved budget.
            tc.armed_bytes -= cap_bytes;
        }
        // SAFETY: `spare` is a non-empty `batch(c)` list of free blocks.
        tc.bins[c].head = unsafe { next_of(spare) };
        tc.bins[c].space = 1;
        tc.bins[c].epoch = epoch;
        tc.armed_mask |= bit;
        unsafe { hardening_mark_alloc(spare, c) };
        stats::note_alloc(size);
        return spare as *mut u8;
    }
    let want = if tc.state == DEAD { 1 } else { b };
    debug_assert!(want == 1 || want == b);
    if want == b {
        let hint = shard_hint(&mut tc.shard);
        if let Some(h) = transfer_pop(c, hint) {
            let epoch = next_epoch(tc);
            if tc.bins[c].epoch == 0 {
                tc.armed_bytes += cap_bytes;
            }
            let bin = &mut tc.bins[c];
            debug_assert!(bin.head == 0);
            // SAFETY: every chain in TRANSFER holds `batch(c) >= 2` blocks; O(1).
            bin.head = unsafe { next_of(h) };
            bin.space = 1;
            bin.epoch = epoch;
            tc.armed_mask |= bit;
            unsafe { hardening_mark_alloc(h, c) };
            stats::note_alloc(size);
            return h as *mut u8;
        }
    }
    let (head, n) = refill_for(params, c, want);
    if head == 0 {
        return core::ptr::null_mut();
    }
    if tc.state == DEAD {
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        bin.head = unsafe { next_of(head) };
        bin.space = 0;
        bin.epoch = 0;
        tc.armed_mask &= !bit;
    } else {
        let epoch = next_epoch(tc);
        if tc.bins[c].epoch == 0 {
            tc.armed_bytes += cap_bytes;
        }
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        bin.head = unsafe { next_of(head) };
        bin.space = (b - (n - 1)) as u32;
        bin.epoch = epoch;
        tc.armed_mask |= bit;
    }
    unsafe { hardening_mark_alloc(head, c) };
    stats::note_alloc(size);
    head as *mut u8
}
