//! `imp` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(feature = "profile")]
use crate::stats;
#[cfg(feature = "profile")]
use core::cell::UnsafeCell;
#[cfg(feature = "profile")]
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "profile")]
use std::thread_local;

#[cfg(feature = "profile")]
mod engine {
    use super::*;
    struct LocalProfile {
        hist: HeapHistogram,
        epoch: u64,
    }

    thread_local! {
        /// Per-thread counters + epoch. Const-initialised and without `Drop`,
        /// so the TLS remains accessible while the classical exit guard flushes it.
        pub(in super::super) static THREAD_PROFILE: UnsafeCell<LocalProfile> = const {
            UnsafeCell::new(LocalProfile {
                hist: HeapHistogram::zeroed(),
                epoch: 0,
            })
        };
    }

    pub(in super::super) static ALLOC_COUNTS: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    pub(in super::super) static DEALLOC_COUNTS: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    pub(in super::super) static ALLOC_BYTES: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    pub(in super::super) static DEALLOC_BYTES: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    pub(in super::super) static ALIGN_COUNTS: [AtomicU64; PROFILE_ALIGN_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_ALIGN_BUCKETS];
    pub(in super::super) static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    pub(in super::super) static ALLOC_ZEROED_COUNT: AtomicU64 = AtomicU64::new(0);
    pub(in super::super) static ALLOC_FAIL_COUNT: AtomicU64 = AtomicU64::new(0);
    pub(in super::super) static THREADS_COMMITTED: AtomicU64 = AtomicU64::new(0);
    /// Global profile epoch. Even values are active epochs; odd values mean a
    /// reset is currently zeroing the committed global totals. Using a pure
    /// atomic (no `Mutex`) keeps `reset_profile()` and the fork child handler
    /// deadlock-free even if `fork()` happens during a reset on another thread.
    pub(in super::super) static PROFILE_EPOCH: AtomicU64 = AtomicU64::new(2);

    #[inline(always)]
    fn local_matches_epoch(t: &mut LocalProfile, epoch: u64) {
        let even_epoch = epoch & !1;
        if t.epoch != even_epoch {
            t.hist = HeapHistogram::zeroed();
            t.epoch = even_epoch;
        }
    }

    #[inline(always)]
    fn load_even_epoch() -> u64 {
        loop {
            let e = PROFILE_EPOCH.load(Ordering::Acquire);
            if e & 1 == 0 {
                return e;
            }
            std::hint::spin_loop();
        }
    }

    #[inline(always)]
    pub(in super::super) fn bump_local(f: impl FnOnce(&mut HeapHistogram)) {
        let epoch = PROFILE_EPOCH.load(Ordering::Relaxed) & !1;
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: `THREAD_PROFILE` is this thread's private TLS cell.
            // Profile hooks never allocate, lock, panic, or re-enter, so no
            // other reference to the cell can be live here.
            let t = unsafe { &mut *cell.get() };
            local_matches_epoch(t, epoch);
            f(&mut t.hist);
        });
    }

    pub(in super::super) fn heap_histogram_impl() -> HeapHistogram {
        let mut out = HeapHistogram::zeroed();
        let epoch = load_even_epoch();
        for i in 0..PROFILE_SIZE_BUCKETS {
            out.alloc_counts[i] = ALLOC_COUNTS[i].load(Ordering::Relaxed);
            out.dealloc_counts[i] = DEALLOC_COUNTS[i].load(Ordering::Relaxed);
            out.alloc_bytes[i] = ALLOC_BYTES[i].load(Ordering::Relaxed);
            out.dealloc_bytes[i] = DEALLOC_BYTES[i].load(Ordering::Relaxed);
        }
        for (slot, counter) in out.align_counts.iter_mut().zip(ALIGN_COUNTS.iter()) {
            *slot = counter.load(Ordering::Relaxed);
        }
        out.realloc_count = REALLOC_COUNT.load(Ordering::Relaxed);
        out.alloc_zeroed_count = ALLOC_ZEROED_COUNT.load(Ordering::Relaxed);
        out.alloc_fail_count = ALLOC_FAIL_COUNT.load(Ordering::Relaxed);
        out.slow = SlowCounters::load_committed();
        if let Ok(local) = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no other reference is live.
            let t = unsafe { &mut *cell.get() };
            local_matches_epoch(t, epoch);
            t.hist
        }) {
            out.add_assign(&local);
        }
        out
    }

    pub(in super::super) fn snapshot_profile_impl() -> ProfileSnapshot {
        ProfileSnapshot {
            histogram: heap_histogram(),
            rss_bytes: stats::current_rss_bytes(),
            peak_rss_bytes: stats::peak_rss_bytes(),
            cached_bytes_current_thread: crate::classical::cached_bytes_current_thread(),
            threads_committed: THREADS_COMMITTED.load(Ordering::Relaxed),
        }
    }

    fn add_into_atomics(h: &HeapHistogram, add: bool) {
        macro_rules! apply {
            ($atomic:expr, $v:expr) => {
                if $v != 0 {
                    if add {
                        $atomic.fetch_add($v, Ordering::Relaxed);
                    } else {
                        $atomic.fetch_sub($v, Ordering::Relaxed);
                    }
                }
            };
        }
        for i in 0..PROFILE_SIZE_BUCKETS {
            apply!(ALLOC_COUNTS[i], h.alloc_counts[i]);
            apply!(DEALLOC_COUNTS[i], h.dealloc_counts[i]);
            apply!(ALLOC_BYTES[i], h.alloc_bytes[i]);
            apply!(DEALLOC_BYTES[i], h.dealloc_bytes[i]);
        }
        for (counter, value) in ALIGN_COUNTS.iter().zip(h.align_counts.iter()) {
            apply!(counter, *value);
        }
        apply!(REALLOC_COUNT, h.realloc_count);
        apply!(ALLOC_ZEROED_COUNT, h.alloc_zeroed_count);
        apply!(ALLOC_FAIL_COUNT, h.alloc_fail_count);
        h.slow.commit_into_atomics_signed(add);
    }

    fn commit_local() {
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no other reference is live.
            let t = unsafe { &mut *cell.get() };
            loop {
                let epoch = load_even_epoch();
                local_matches_epoch(t, epoch);
                let h = &mut t.hist;
                let nonzero = !h.is_zero();
                if nonzero {
                    add_into_atomics(h, true);
                }
                THREADS_COMMITTED.fetch_add(1, Ordering::Relaxed);
                if PROFILE_EPOCH.load(Ordering::Acquire) == epoch {
                    *h = HeapHistogram::zeroed();
                    break;
                }
                // A reset overlapped our commit: roll back our exact deltas
                // (commutative `fetch_sub` undoes `fetch_add` modulo 2^64) so
                // pre-reset local activity cannot leak into the new epoch.
                if nonzero {
                    add_into_atomics(h, false);
                }
                THREADS_COMMITTED.fetch_sub(1, Ordering::Relaxed);
            }
        });
    }

    pub(in super::super) fn flush_profile_thread_impl() {
        commit_local();
    }

    fn zero_globals() {
        for i in 0..PROFILE_SIZE_BUCKETS {
            ALLOC_COUNTS[i].store(0, Ordering::Relaxed);
            DEALLOC_COUNTS[i].store(0, Ordering::Relaxed);
            ALLOC_BYTES[i].store(0, Ordering::Relaxed);
            DEALLOC_BYTES[i].store(0, Ordering::Relaxed);
        }
        for slot in &ALIGN_COUNTS {
            slot.store(0, Ordering::Relaxed);
        }
        REALLOC_COUNT.store(0, Ordering::Relaxed);
        ALLOC_ZEROED_COUNT.store(0, Ordering::Relaxed);
        ALLOC_FAIL_COUNT.store(0, Ordering::Relaxed);
        THREADS_COMMITTED.store(0, Ordering::Relaxed);
        SlowCounters::clear_atomics();
    }

    pub(in super::super) fn reset_profile_impl() {
        // Seqlock CAS: even e -> odd e+1 (reset in progress) -> even e+2.
        loop {
            let e = PROFILE_EPOCH.load(Ordering::Relaxed);
            if e & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            if PROFILE_EPOCH
                .compare_exchange_weak(e, e + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                zero_globals();
                PROFILE_EPOCH.store(e + 2, Ordering::Release);
                let _ = THREAD_PROFILE.try_with(|cell| {
                    // SAFETY: this thread's own TLS cell.
                    let t = unsafe { &mut *cell.get() };
                    t.hist = HeapHistogram::zeroed();
                    t.epoch = e + 2;
                });
                break;
            }
        }
    }

    /// Fork-child reset: never spins on the odd epoch, because the thread that
    /// set it may not exist in the child process. Forces an even epoch and
    /// clears committed globals and this thread's local counters directly.
    #[cfg(all(target_os = "linux", not(miri)))]
    pub(in super::super) fn fork_reset() {
        let e = PROFILE_EPOCH.load(Ordering::Relaxed);
        let new_even = (e & !1).wrapping_add(2);
        PROFILE_EPOCH.store(new_even | 1, Ordering::Relaxed);
        zero_globals();
        PROFILE_EPOCH.store(new_even, Ordering::Release);
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: this thread's own TLS cell.
            let t = unsafe { &mut *cell.get() };
            t.hist = HeapHistogram::zeroed();
            t.epoch = new_even;
        });
    }
}

#[cfg(not(feature = "profile"))]
pub(super) mod stub {
    use super::*;

    pub(in super::super) fn heap_histogram_impl() -> HeapHistogram {
        HeapHistogram::zeroed()
    }

    pub(in super::super) fn snapshot_profile_impl() -> ProfileSnapshot {
        ProfileSnapshot::default()
    }

    pub(in super::super) fn flush_profile_thread_impl() {}

    pub(in super::super) fn reset_profile_impl() {}
}

/// Histogram snapshot merged from committed totals and the calling thread's
/// live counters. Returns all zeros when the `profile` feature is disabled.
pub fn heap_histogram() -> HeapHistogram {
    #[cfg(feature = "profile")]
    {
        engine::heap_histogram_impl()
    }
    #[cfg(not(feature = "profile"))]
    {
        stub::heap_histogram_impl()
    }
}

/// Full profile snapshot. Returns `ProfileSnapshot::default()` when the
/// `profile` feature is disabled.
pub fn snapshot_profile() -> ProfileSnapshot {
    #[cfg(feature = "profile")]
    {
        engine::snapshot_profile_impl()
    }
    #[cfg(not(feature = "profile"))]
    {
        stub::snapshot_profile_impl()
    }
}

/// Commit the calling thread's local counters into the process-wide totals and
/// reset its local counters. Increments `threads_committed`. No-op when the
/// `profile` feature is disabled or during TLS teardown.
pub fn flush_profile_thread() {
    #[cfg(feature = "profile")]
    {
        engine::flush_profile_thread_impl();
    }
    #[cfg(not(feature = "profile"))]
    {
        stub::flush_profile_thread_impl();
    }
}

/// Zero the committed process-wide totals and the calling thread's local
/// counters, and advance the global profile epoch.
///
/// Other live threads discard their unflushed pre-reset local counters the next
/// time they touch their local profile (next allocation hook, explicit
/// `flush_profile_thread()`, or `heap_histogram()`/`snapshot_profile()` call on
/// that thread), so pre-reset unflushed activity does not pollute post-reset
/// counts. Concurrent flushes that straddle a reset roll back their deltas.
/// No-op when the `profile` feature is disabled.
pub fn reset_profile() {
    #[cfg(feature = "profile")]
    {
        engine::reset_profile_impl();
    }
    #[cfg(not(feature = "profile"))]
    {
        stub::reset_profile_impl();
    }
}

/// Internal: flush the calling thread's profile on thread exit (called by the
/// classical exit guard after draining caches).
#[cfg(feature = "profile")]
#[inline]
pub(crate) fn flush_current_thread_on_exit() {
    engine::flush_profile_thread_impl();
}

/// Internal: clear committed totals and the current thread's local counters in
/// a `fork()` child. Called from the Linux `pthread_atfork` child handler;
/// touches atomics and TLS only, never allocates, locks, or spins on another
/// thread's epoch. The parent process is unaffected (copy-on-write).
#[cfg(all(feature = "profile", target_os = "linux", not(miri)))]
#[inline]
pub(crate) fn fork_reset_child() {
    engine::fork_reset();
}

#[cfg(feature = "profile")]
pub(super) use engine::bump_local;
