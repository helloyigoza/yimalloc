//! `imp` submodule.
#[allow(unused_imports)]
use super::*;

///
/// `const`, so callers can use it in `if` statements that the optimiser folds
/// away entirely in the disabled configuration.
pub const fn stats_enabled() -> bool {
    cfg!(any(feature = "stats", test))
}

/// Snapshot of the global counters. All fields are cumulative operation counts
/// except `live_*`, which are current values. Counters use relaxed wrapping
/// atomics, so a snapshot taken under concurrency may be momentarily
/// inconsistent across fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub live_bytes: usize,
    pub live_allocations: usize,
    pub total_allocated: usize,
    pub total_deallocated: usize,
}

#[cfg(any(feature = "stats", test))]
pub(super) mod engine {
    use super::*;
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::thread_local;

    /// Flush the thread-local batch once its score reaches this value.
    const FLUSH_SCORE: u32 = 64;

    /// Pad every hot-written global atomic onto its own cache line.
    #[repr(align(64))]
    pub(crate) struct CachePadded(AtomicUsize);

    pub(in super::super) static LIVE_BYTES: CachePadded = CachePadded(AtomicUsize::new(0));
    pub(in super::super) static LIVE_ALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));
    pub(in super::super) static TOTAL_ALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));
    pub(in super::super) static TOTAL_DEALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));

    /// Current counter epoch (lock-free: no `Mutex` in `stats`, so `fork()`
    /// children never inherit a held stats lock from vanished threads).
    pub(in super::super) static STATS_EPOCH: AtomicU64 = AtomicU64::new(1);

    /// One point per operation plus one point per KiB of touched bytes. Capped
    /// at 64 so a single absurd size still forces an immediate flush without
    /// overflowing the score.
    #[inline(always)]
    fn score_inc(bytes: usize) -> u32 {
        1 + ((bytes >> 10).min((FLUSH_SCORE - 1) as usize) as u32)
    }

    struct ThreadStats {
        /// Net buffered live-byte delta (may be negative when freeing blocks
        /// allocated before the last flush).
        live_bytes: i64,
        live_allocs: i64,
        total_allocs: u64,
        total_deallocs: u64,
        /// Batch score; the thread flushes once it reaches `FLUSH_SCORE`.
        flush_score: u32,
        local_epoch: u64,
    }

    impl ThreadStats {
        const fn new() -> Self {
            Self {
                live_bytes: 0,
                live_allocs: 0,
                total_allocs: 0,
                total_deallocs: 0,
                flush_score: 0,
                local_epoch: 0,
            }
        }

        #[inline]
        fn reset_local(&mut self, epoch: u64) {
            self.live_bytes = 0;
            self.live_allocs = 0;
            self.total_allocs = 0;
            self.total_deallocs = 0;
            self.flush_score = 0;
            self.local_epoch = epoch;
        }

        /// Flush buffered deltas (cold path). If `reset_stats()` advanced the
        /// epoch since these deltas were buffered, they belong to the previous
        /// epoch and are discarded rather than polluting post-reset counters.
        /// Flush buffered deltas into cache-line-padded global atomics using
        /// only `fetch_add` (Relaxed).
        #[cold]
        #[inline(never)]
        fn flush(&mut self) {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if self.local_epoch == epoch {
                if self.total_allocs != 0 {
                    TOTAL_ALLOCS
                        .0
                        .fetch_add(self.total_allocs as usize, Ordering::Relaxed);
                }
                if self.total_deallocs != 0 {
                    TOTAL_DEALLOCS
                        .0
                        .fetch_add(self.total_deallocs as usize, Ordering::Relaxed);
                }
                if self.live_bytes != 0 {
                    LIVE_BYTES
                        .0
                        .fetch_add(self.live_bytes as usize, Ordering::Relaxed);
                }
                if self.live_allocs != 0 {
                    LIVE_ALLOCS
                        .0
                        .fetch_add(self.live_allocs as usize, Ordering::Relaxed);
                }
            }
            self.reset_local(epoch);
        }
    }

    // Keep `THREAD_STATS` free of `Drop` so rustc lowers it to a native ELF TLS
    // slot (a single `fs:`-relative load, no lazy-init wrapper on the hot path).
    // A separate tiny guard handles thread-exit flushing, exactly like the
    // allocator's own Tcache exit guard.
    struct StatsExitGuard;

    impl Drop for StatsExitGuard {
        fn drop(&mut self) {
            let _ = THREAD_STATS.try_with(|cell| {
                // SAFETY: this thread's own TLS cell; only atomics are touched
                // by `flush`, never `Mutex`es or TLS initialisers.
                unsafe { &mut *cell.get() }.flush();
            });
        }
    }

    thread_local! {
        pub(in super::super) static THREAD_STATS: UnsafeCell<ThreadStats> =
            const { UnsafeCell::new(ThreadStats::new()) };
        pub(in super::super) static STATS_GUARD: StatsExitGuard = const { StatsExitGuard };
    }

    #[inline(always)]
    fn with_local(f: impl FnOnce(&mut ThreadStats)) {
        // Const-initialised `UnsafeCell` in TLS: after first touch this is one
        // TLS pointer load, no lazy-init branch or allocation. `try_with`
        // returns `Err` only during/after TLS teardown; dropping a counter
        // update then is harmless (thread is already exiting).
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: `cell` is this thread's private TLS cell; hooks never
            // allocate, panic, or re-enter, so no other reference is live.
            f(unsafe { &mut *cell.get() });
        });
    }

    /// Cold half of the per-operation epoch check: when `clear()` bumped the
    /// epoch, drop stale pre-reset buffered deltas and re-baseline to the new
    /// epoch. Kept out of line so the hot path only pays one relaxed global
    /// load and a compare.
    #[cold]
    #[inline(never)]
    fn cold_reset_local(t: &mut ThreadStats, epoch: u64) {
        t.reset_local(epoch);
        // Arm the thread-exit guard once so `THREAD_STATS` itself never needs a
        // `Drop` wrapper.
        let _ = STATS_GUARD.try_with(|_| ());
    }

    #[inline(always)]
    pub(crate) fn note_alloc(size: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            t.live_bytes = t.live_bytes.wrapping_add(size as i64);
            t.live_allocs = t.live_allocs.wrapping_add(1);
            t.total_allocs = t.total_allocs.wrapping_add(1);
            t.flush_score = t.flush_score.wrapping_add(score_inc(size));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    #[inline(always)]
    pub(crate) fn note_dealloc(size: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            t.live_bytes = t.live_bytes.wrapping_sub(size as i64);
            t.live_allocs = t.live_allocs.wrapping_sub(1);
            t.total_deallocs = t.total_deallocs.wrapping_add(1);
            t.flush_score = t.flush_score.wrapping_add(score_inc(size));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    /// In-place resize of a live block (same size class / System realloc):
    /// adjusts buffered `live_bytes` only; operation totals are unchanged.
    #[inline(always)]
    pub(crate) fn note_realloc(old: usize, new: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            if new >= old {
                t.live_bytes = t.live_bytes.wrapping_add((new - old) as i64);
            } else {
                t.live_bytes = t.live_bytes.wrapping_sub((old - new) as i64);
            }
            t.flush_score = t.flush_score.wrapping_add(score_inc(old.abs_diff(new)));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    #[inline]
    pub(crate) fn snapshot() -> HeapStats {
        let mut s = HeapStats {
            live_bytes: LIVE_BYTES.0.load(Ordering::Relaxed),
            live_allocations: LIVE_ALLOCS.0.load(Ordering::Relaxed),
            total_allocated: TOTAL_ALLOCS.0.load(Ordering::Relaxed),
            total_deallocated: TOTAL_DEALLOCS.0.load(Ordering::Relaxed),
        };
        let epoch = STATS_EPOCH.load(Ordering::Relaxed);
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; `snapshot` does not flush
            // or mutate the cell, so a shared read is sufficient.
            let t = unsafe { &*cell.get() };
            if t.local_epoch == epoch {
                s.live_bytes = (s.live_bytes as i64).wrapping_add(t.live_bytes) as usize;
                s.live_allocations =
                    (s.live_allocations as i64).wrapping_add(t.live_allocs) as usize;
                s.total_allocated = s.total_allocated.wrapping_add(t.total_allocs as usize);
                s.total_deallocated = s.total_deallocated.wrapping_add(t.total_deallocs as usize);
            }
        });
        s
    }

    #[inline]
    pub(crate) fn clear() {
        // Bump epoch first so other live threads stop adding their old-epoch
        // local deltas into the reset generation.
        let epoch = STATS_EPOCH.load(Ordering::Relaxed).wrapping_add(1);
        STATS_EPOCH.store(epoch, Ordering::Release);
        LIVE_BYTES.0.store(0, Ordering::Relaxed);
        LIVE_ALLOCS.0.store(0, Ordering::Relaxed);
        TOTAL_ALLOCS.0.store(0, Ordering::Relaxed);
        TOTAL_DEALLOCS.0.store(0, Ordering::Relaxed);
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no reference escapes.
            unsafe { &mut *cell.get() }.reset_local(epoch);
        });
    }
}

#[cfg(not(any(feature = "stats", test)))]
pub(super) mod stub {
    use super::HeapStats;

    #[inline(always)]
    pub(crate) fn note_alloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_dealloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_realloc(_old: usize, _new: usize) {}

    #[inline(always)]
    pub(crate) fn snapshot() -> HeapStats {
        HeapStats::default()
    }

    #[inline(always)]
    pub(crate) fn clear() {}
}

/// Current counter snapshot (all zeros when the `stats` feature is disabled).
///
/// Includes the calling thread's unflushed local deltas. Other live threads'
/// deltas become visible in batches (every 64 score points — one point per
/// operation plus one per KiB touched, so at most 64 operations or ~64 KiB of
/// byte churn — and on thread exit). Exact after all worker threads have joined.
pub fn heap_stats() -> HeapStats {
    #[cfg(any(feature = "stats", test))]
    {
        engine::snapshot()
    }
    #[cfg(not(any(feature = "stats", test)))]
    {
        stub::snapshot()
    }
}

/// Zero the counters. No-op when the `stats` feature is disabled.
///
/// Unflushed local deltas buffered by threads before the reset belong to the
/// previous epoch and are discarded on each thread's next flush/exit, so
/// pre-reset activity cannot pollute post-reset totals.
///
/// Like the pre-v2 counter, this is intended for quiescent/balanced heaps:
/// resetting while blocks are still live makes their later deallocation
/// subtract from a zeroed counter.
pub fn reset_stats() {
    #[cfg(any(feature = "stats", test))]
    {
        engine::clear()
    }
    #[cfg(not(any(feature = "stats", test)))]
    {
        stub::clear()
    }
}
