//! `arm` submodule.
#[allow(unused_imports)]
use super::*;

/// Verify `spare_mask`, `armed_mask`, and `large_mask` match the arrays.
#[cfg(any(test, debug_assertions))]
pub(super) fn assert_mask_invariants(tc: &Tcache) {
    let mut sm = 0u64;
    let mut am = 0u64;
    for c in 0..SMALL_CLASSES {
        if tc.spares[c] != 0 {
            sm |= 1u64 << c;
        }
        if tc.bins[c].epoch != 0 {
            am |= 1u64 << c;
        }
    }
    let mut lm = 0u64;
    for (i, slot) in tc.large[..tc.large_slots].iter().enumerate() {
        if slot.ptr != 0 {
            lm |= 1u64 << i;
        }
    }
    assert_eq!(tc.spare_mask, sm, "spare_mask mismatch");
    assert_eq!(tc.armed_mask, am, "armed_mask mismatch");
    assert_eq!(tc.large_mask, lm, "large_mask mismatch");
    assert!(!tc.large[tc.large_slots..].iter().any(|s| s.ptr != 0));
}

/// Arm `tcache` before forming any `&mut Tcache` reference.
///
/// Marks `state = DEAD` first so any re-entrant allocation during TLS destructor
/// registration runs uncached without re-entering `try_arm` or aliasing `&mut Tcache`.
pub(super) unsafe fn try_arm(t: *mut Tcache, arm_exit_guard: fn(*mut Tcache) -> bool) {
    #[cfg(feature = "profile")]
    crate::profile::note_try_arm();
    // Mark DEAD first: `pthread_atfork` may allocate internally, and that
    // re-entrant allocation must run uncached instead of re-entering here.
    unsafe { (*t).state = DEAD };
    crate::fork_support::maybe_install();
    if arm_exit_guard(t) {
        let tc = unsafe { &mut *t };
        for (c, bin) in tc.bins.iter().enumerate() {
            debug_assert_eq!(
                bin.head, 0,
                "classical try_arm: bin {c} not empty in FRESH state"
            );
            debug_assert_eq!(
                bin.space, 0,
                "classical try_arm: bin {c} space in FRESH state"
            );
            debug_assert_eq!(
                bin.epoch, 0,
                "classical try_arm: bin {c} armed in FRESH state"
            );
        }
        tc.armed_bytes = 0;
        tc.armed_mask = 0;
        tc.spare_mask = 0;
        tc.large_mask = 0;
        tc.epoch_clock = 0;
        tc.state = ARMED;
        if !tc.hooks_registered {
            register_profile_hooks(tc.hooks);
            tc.hooks_registered = true;
        }
        // Publish on this thread only (cold FRESH -> ARMED transition).
        let _ = CURRENT_TC.try_with(|cur| cur.set(t));
    }
}

/// Drain small & large caches of `t` (keeping `state` unchanged) and return
/// the cached bytes that were released. Used by `purge_current_thread()`.
///
/// # Safety
/// `t` is a valid thread-local `Tcache` pointer for the calling thread.
pub(super) unsafe fn tcache_purge(t: *mut Tcache) -> usize {
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        return 0;
    }
    let before = cached_bytes_of(tc);
    for c in 0..SMALL_CLASSES {
        drain_bin_to_pages(tc, c);
    }
    let params = tc.params;
    let mut freed_large = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
    let mut n_large = 0usize;
    for i in 0..tc.large_slots {
        let slot = tc.large[i];
        if slot.ptr != 0 {
            freed_large[n_large] = slot;
            n_large += 1;
            tc.large[i] = LargeSlot::EMPTY;
        }
    }
    tc.large_mask = 0;
    tc.large_bytes = 0;
    tc.armed_bytes = 0;
    tc.armed_mask = 0;
    tc.spare_mask = 0;
    for slot in &freed_large[..n_large] {
        if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
            // SAFETY: slot holds a live `os::big_alloc` allocation with this layout.
            unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
        }
    }
    debug_assert!(tc.state == ARMED);
    #[cfg(any(test, debug_assertions))]
    assert_mask_invariants(tc);
    before
}

/// Reduce `cached_bytes_of(tc)` to `<= max_bytes` (or as close as possible by
/// emptying every non-empty cache class/slot) without setting `state = DEAD`.
/// Returns the bytes released. Evicts large slots first (round-robin), then
/// coldest non-empty classes (oldest `bin.epoch` first). Bounded to at most
/// `large_slots + SMALL_CLASSES` evictions, each strictly shrinking cached bytes.
///
/// # Safety
/// `t` is a valid thread-local `Tcache` pointer for the calling thread.
pub(super) unsafe fn tcache_trim(t: *mut Tcache, max_bytes: usize) -> usize {
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        return 0;
    }
    let before = cached_bytes_of(tc);
    if before <= max_bytes {
        return 0;
    }
    let params = tc.params;
    let mut guard_steps = 0usize;
    let max_steps = tc.large_slots + SMALL_CLASSES * 2 + 4;
    while cached_bytes_of(tc) > max_bytes && guard_steps < max_steps {
        guard_steps += 1;
        if tc.large_mask != 0 {
            let idx = tc.large_cursor % tc.large_slots;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_mask &= !(1u64 << idx);
                tc.large_bytes -= slot.size;
                if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                    // SAFETY: slot holds a live `os::big_alloc` allocation.
                    unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
                }
                continue;
            }
            // Stale mask bits are never expected, but fall through to bins.
        }
        let clock = tc.epoch_clock;
        let mut best_c = usize::MAX;
        let mut best_age = 0u32;
        for c in 0..SMALL_CLASSES {
            let has_blocks = tc.spares[c] != 0 || (tc.bins[c].epoch != 0 && tc.bins[c].head != 0);
            if !has_blocks {
                continue;
            }
            let epoch = tc.bins[c].epoch;
            let age = if epoch == 0 {
                u32::MAX
            } else {
                clock.wrapping_sub(epoch)
            };
            if best_c == usize::MAX || age > best_age {
                best_c = c;
                best_age = age;
            }
        }
        if best_c != usize::MAX {
            drain_bin_to_pages(tc, best_c);
        } else {
            break;
        }
    }
    let freed_total = before.saturating_sub(cached_bytes_of(tc));
    #[cfg(any(test, debug_assertions))]
    assert_mask_invariants(tc);
    freed_total
}

/// Public-facing crate hooks for `lib.rs`.
pub(crate) unsafe fn purge_current_thread_impl() -> usize {
    quar_flush_to_pages();
    CURRENT_TC
        .try_with(|c| {
            let p = c.get();
            if p.is_null() {
                0
            } else {
                // SAFETY: `CURRENT_TC` is only set to this thread's live `Tcache`.
                unsafe { tcache_purge(p) }
            }
        })
        .unwrap_or(0)
}

pub(crate) unsafe fn trim_current_thread_impl(max_bytes: usize) -> usize {
    CURRENT_TC
        .try_with(|c| {
            let p = c.get();
            if p.is_null() {
                0
            } else {
                // SAFETY: as above; `Cell` access is re-entrancy safe.
                unsafe { tcache_trim(p, max_bytes) }
            }
        })
        .unwrap_or(0)
}

/// Called by the exit guard: drain small & large caches and run uncached from now on.
pub(super) fn thread_exit(t: *mut Tcache) {
    quar_flush_to_pages();
    if t.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    {
        let tc = unsafe { &*t };
        let cached_bytes = tc.armed_bytes.saturating_add(tc.large_bytes);
        crate::profile::note_thread_exit_drains();
        crate::profile::note_thread_exit_cached_bytes(cached_bytes);
    }
    let (large, params) = {
        let tc = unsafe { &mut *t };
        tc.state = DEAD;
        for c in 0..SMALL_CLASSES {
            drain_bin_to_pages(tc, c);
        }
        tc.armed_bytes = 0;
        tc.armed_mask = 0;
        tc.spare_mask = 0;
        let saved = tc.large;
        tc.large = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
        tc.large_mask = 0;
        tc.large_bytes = 0;
        (saved, tc.params)
    };
    for slot in large {
        if slot.ptr != 0 {
            if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                // SAFETY: slot holds a live allocation from this policy's `big_alloc`.
                unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
            }
        }
    }
    // Clear `CURRENT_TC` only if it still points at the exiting cache.
    let _ = CURRENT_TC.try_with(|cur| {
        if cur.get() == t {
            cur.set(core::ptr::null_mut());
        }
    });
}
