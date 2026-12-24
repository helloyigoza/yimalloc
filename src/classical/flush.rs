//! `flush` submodule.
#[allow(unused_imports)]
use super::*;

/// Push a detached chain back to lock-free `TRANSFER[c]`, `central.chains`, or owning pages.
pub(super) fn flush_chain_to_backend(tc: &mut Tcache, c: usize, chain: usize, blocks: usize) {
    let hint = shard_hint(&mut tc.shard);
    flush_chain_to_backend_for(tc.params, c, chain, blocks, hint);
}

#[cold]
#[inline(never)]
pub(super) unsafe fn flush_slow(t: *mut Tcache, c: usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_flush_slow();
    if unsafe { (*t).state } == FRESH {
        // Detach the pending freed block before `try_arm`: `exit_guard::arm()`
        // may trigger re-entrant allocations/frees (e.g. glibc pthread_key /
        // `__cxa_thread_atexit_impl` calling `calloc(1, 32)` on the same class).
        let bin = unsafe { (*t).bins.get_unchecked_mut(c) };
        let pending = bin.head;
        bin.head = 0;
        bin.space = 0;
        bin.epoch = 0;
        unsafe { (*t).armed_mask &= !(1u64 << c) };
        unsafe { try_arm(t, (*t).arm_exit_guard) };
        let tc = unsafe { &mut *t };
        if tc.state == ARMED {
            if pending != 0 {
                let b = batch_p(tc.params, c);
                let epoch = next_epoch(tc);
                let bin = &mut tc.bins[c];
                debug_assert!(bin.head == 0 && bin.epoch == 0);
                // SAFETY: `pending` is the lone freed block for this freshly armed bin.
                unsafe { set_next(pending, 0) };
                bin.head = pending;
                bin.space = (b - 1) as u32;
                bin.epoch = epoch;
                tc.armed_mask |= 1u64 << c;
                tc.armed_bytes += b * class_size(c);
                if tc.armed_bytes > tc.params.bin_budget {
                    unsafe { flush_coldest(t, c) };
                }
            }
            return;
        } else {
            if pending != 0 {
                unsafe { set_next(pending, 0) };
                let mut unmap = 0usize;
                {
                    let mut central = lock(&CENTRAL[c].0);
                    unsafe { return_blocks_to_pages(&mut central, pending, c, &mut unmap) };
                }
                unsafe { unmap_pages_for(tc.params, unmap) };
            }
            drain_bin_to_pages(tc, c);
            return;
        }
    }
    let tc = unsafe { &mut *t };
    if tc.state == DEAD {
        drain_bin_to_pages(tc, c);
        return;
    }
    if tc.bins[c].space != u32::MAX {
        return;
    }
    let b = batch_p(tc.params, c);
    let cap_bytes = b * class_size(c);
    let bit = 1u64 << c;
    // Lazily arm a previously disarmed bin on its first free underflow.
    if tc.bins[c].epoch == 0 {
        let epoch = next_epoch(tc);
        let bin = &mut tc.bins[c];
        debug_assert!(unsafe { next_of(bin.head) } == 0);
        bin.space = (b - 1) as u32;
        bin.epoch = epoch;
        tc.armed_mask |= bit;
        tc.armed_bytes += cap_bytes;
        if tc.armed_bytes > tc.params.bin_budget {
            unsafe { flush_coldest(t, c) };
        }
        return;
    }

    let epoch = next_epoch(tc);
    let bin = &mut tc.bins[c];
    // O(1) split: keep the newly freed `bin.head` and detach the `b`-block tail.
    let keep_head = bin.head;
    let chain = unsafe { next_of(keep_head) };
    unsafe { set_next(keep_head, 0) };
    bin.head = keep_head;
    bin.space = (b - 1) as u32;
    bin.epoch = epoch;
    tc.armed_mask |= bit;

    if tc.spares[c] == 0 {
        if tc.armed_bytes + cap_bytes <= tc.params.bin_budget {
            tc.spares[c] = chain;
            tc.spare_mask |= bit;
            tc.armed_bytes += cap_bytes;
        } else {
            flush_chain_to_backend(tc, c, chain, b);
        }
        return;
    }
    // Retain the fresher `chain` in `spares[c]` and flush the colder batch.
    let to_flush = tc.spares[c];
    tc.spares[c] = chain;
    flush_chain_to_backend(tc, c, to_flush, b);
    if tc.armed_bytes > tc.params.bin_budget {
        unsafe { flush_coldest(t, c) };
    }
}

/// Move every cached block of class `c` back to its owning page (disarms class `c`).
pub(super) fn drain_bin_to_pages(tc: &mut Tcache, c: usize) {
    let head = tc.bins[c].head;
    let spare = tc.spares[c];
    let was_armed = tc.bins[c].epoch != 0;
    tc.bins[c].head = 0;
    tc.bins[c].space = 0;
    tc.bins[c].epoch = 0;
    tc.spares[c] = 0;
    let bit = 1u64 << c;
    tc.armed_mask &= !bit;
    tc.spare_mask &= !bit;
    if tc.state != DEAD {
        let cap = batch_p(tc.params, c) * class_size(c);
        if was_armed {
            tc.armed_bytes -= cap;
        }
        if spare != 0 {
            tc.armed_bytes -= cap;
        }
    }
    if head == 0 && spare == 0 {
        return;
    }
    let params = tc.params;
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[c].0);
        if head != 0 {
            unsafe { return_blocks_to_pages(&mut central, head, c, &mut unmap) };
        }
        if spare != 0 {
            unsafe { return_blocks_to_pages(&mut central, spare, c, &mut unmap) };
        }
    }
    unsafe { unmap_pages_for(params, unmap) };
}

/// Slow-path budget enforcement: evict cold caches (excluding `skip_class`) in
/// O(candidates) arithmetic via `spare_mask` / `armed_mask` until
/// `armed_bytes <= bin_budget`:
/// 1. Coldest `spares[c]` (full `batch(c)` chains -> lock-free `TRANSFER`),
/// 2. Coldest empty armed bins (zero locks — disarm so subsequent frees hit `flush_slow`),
/// 3. Coldest populated bins (flushed to backend & disarmed).
///
/// # Safety
/// `t` is this thread's cache. Must not be called with `CENTRAL` locks held.
#[cold]
#[inline(never)]
pub(super) unsafe fn flush_coldest(t: *mut Tcache, skip_class: usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_flush_coldest();
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        // FRESH/DEAD threads stay bounded through `flush_slow`'s drain paths.
        return;
    }
    while tc.armed_bytes > tc.params.bin_budget {
        let clock = tc.epoch_clock;
        let mut best_spare = usize::MAX;
        let mut best_spare_age = 0u32;
        let mut best_empty = usize::MAX;
        let mut best_empty_age = 0u32;
        let mut best_bin = usize::MAX;
        let mut best_bin_age = 0u32;

        let mut sm = tc.spare_mask;
        while sm != 0 {
            let c = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            if c == skip_class || c >= SMALL_CLASSES || tc.spares[c] == 0 {
                continue;
            }
            let epoch = tc.bins[c].epoch;
            let age = if epoch == 0 {
                u32::MAX
            } else {
                clock.wrapping_sub(epoch)
            };
            if best_spare == usize::MAX || age >= best_spare_age {
                best_spare = c;
                best_spare_age = age;
            }
        }

        let mut am = tc.armed_mask;
        while am != 0 {
            let c = am.trailing_zeros() as usize;
            am &= am - 1;
            if c == skip_class || c >= SMALL_CLASSES {
                continue;
            }
            let bin = &tc.bins[c];
            let epoch = bin.epoch;
            if epoch == 0 {
                continue;
            }
            let age = clock.wrapping_sub(epoch);
            if bin.head == 0 {
                if best_empty == usize::MAX || age >= best_empty_age {
                    best_empty = c;
                    best_empty_age = age;
                }
            } else if best_bin == usize::MAX || age >= best_bin_age {
                best_bin = c;
                best_bin_age = age;
            }
        }

        if best_spare != usize::MAX {
            let c = best_spare;
            let b = batch_p(tc.params, c);
            let chain = tc.spares[c];
            tc.spares[c] = 0;
            tc.spare_mask &= !(1u64 << c);
            tc.armed_bytes -= b * class_size(c);
            flush_chain_to_backend(tc, c, chain, b);
        } else if best_empty != usize::MAX {
            let c = best_empty;
            tc.bins[c].space = 0;
            tc.bins[c].epoch = 0;
            tc.armed_mask &= !(1u64 << c);
            tc.armed_bytes -= batch_p(tc.params, c) * class_size(c);
        } else if best_bin != usize::MAX {
            let c = best_bin;
            let b = batch_p(tc.params, c);
            let head = tc.bins[c].head;
            let blocks = b - tc.bins[c].space as usize;
            tc.bins[c].head = 0;
            tc.bins[c].space = 0;
            tc.bins[c].epoch = 0;
            tc.armed_mask &= !(1u64 << c);
            tc.armed_bytes -= b * class_size(c);
            flush_chain_to_backend(tc, c, head, blocks);
        } else {
            break;
        }
    }
}
