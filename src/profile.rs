//! Allocation profiling (`profile` feature) and safe profiling APIs.
//!
//! The `profile` cargo feature is **off by default**. When it is disabled:
//! every public function in this module is still available and panic-free,
//! `profile_enabled()` returns `false`, `heap_histogram()` and
//! `snapshot_profile()` return zeroed/default values, and
//! `flush_profile_thread()` / `reset_profile()` are no-ops. Internal hooks are
//! compiled out entirely so the default build pays no cost and adds no fields
//! to the allocator's hot-path `Tcache`.
//!
//! When enabled, every allocation/deallocation records into a per-thread,
//! non-atomic histogram stored in a const-initialised `thread_local!`
//! `UnsafeCell<HeapHistogram>`:
//!
//! * no allocation, no locks, and no atomics on the hot path;
//! * thread-local access uses `try_with` and is safe during TLS teardown;
//! * committed process-wide totals are `[AtomicU64]` arrays updated only by
//!   `flush_profile_thread()` (explicit flush or thread exit);
//! * `heap_histogram()` / `snapshot_profile()` return the committed totals
//!   **plus** the calling thread's live local counters;
//! * `reset_profile()` zeroes the committed totals and the calling thread's
//!   local counters (other live threads keep their unflushed locals until they
//!   flush/exit);
//! * `threads_committed` counts completed profile commit events: explicit
//!   `flush_profile_thread()` calls plus thread-exit flushes (a flush that
//!   cannot reach the thread-local profile, e.g. after TLS teardown, does not
//!   increment it).
//!
//! Accounting semantics:
//!
//! * A successful `alloc` increments `alloc_counts[bucket]`,
//!   `alloc_bytes[bucket] += size`, and `align_counts[align_bucket(align)]`.
//! * A failed `alloc` increments `alloc_fail_count`.
//! * A non-null `dealloc` increments `dealloc_counts[bucket]` and
//!   `dealloc_bytes[bucket] += size` on the **freeing** thread.
//!   `align_counts` records allocation alignments only (never frees).
//! * A successful `alloc_zeroed` behaves like `alloc` and also increments
//!   `alloc_zeroed_count` exactly once; a failed `alloc_zeroed` increments
//!   `alloc_fail_count`.
//! * A successful non-null `realloc` increments `realloc_count`. As a logical
//!   transition, when the normalized old size differs from the new size (or
//!   their buckets differ) it records `dealloc` of the old size and `alloc` of
//!   the new size (including `align_counts` for the new logical allocation);
//!   when old and new size are identical no bucket/byte/alignment counters
//!   change. Internal allocator calls made by `realloc` are not accounted
//!   separately. A failed `realloc` increments `alloc_fail_count` but leaves
//!   the old allocation's accounting untouched and does not increment
//!   `realloc_count`.
//! * `realloc(NULL, n)` behaves as an allocation for bucket/alignment counters
//!   plus `realloc_count += 1` on success (no old allocation to deallocate).
//!
//! Sizes are bucketed with [`size_bucket`]: classes `0..44` from
//! [`class`] cover `1..=65536` bytes (size `0` is normalized to class `0`),
//! followed by 10 log2 buckets for `(64 KiB, 128 KiB]` ... `(32 MiB, 64 MiB]`,
//! with everything above 64 MiB clamped into the last bucket.
//!
//! Slow-path counters live in [`SlowCounters`] and are incremented only at
//! real slow-path seams (refill, flush, central lock, OS pools, cache hits and
//! misses, purge, thread exit). They are feature-gated too and therefore never
//! add branches to the fast path of a default build.

use crate::class;

/// Number of size buckets: 44 class buckets up to 64 KiB plus 10 log2 buckets
/// for larger sizes (with >64 MiB clamped into the last bucket).
pub const PROFILE_SIZE_BUCKETS: usize = class::NUM_CLASSES + 10;

/// Number of alignment buckets: `<=16`, `17..=64`, `65..=256`, `257..=1024`,
/// `1025..=4096`, `>4096`.
pub const PROFILE_ALIGN_BUCKETS: usize = 6;

/// True when the `profile` feature is compiled in.
///
/// `const`, so disabled builds can fold every check away.
pub const fn profile_enabled() -> bool {
    cfg!(feature = "profile")
}

/// Map a requested size to a histogram bucket in `0..PROFILE_SIZE_BUCKETS`.
///
/// Sizes `0..=65536` map to the 44 geometric classes (size 0 is treated as the
/// minimum allocation and maps to class 0). Sizes above 64 KiB use 10 log2
/// buckets: `(64KiB, 128KiB]` -> 44, ..., `(32MiB, 64MiB]` -> 53; sizes above
/// 64 MiB are clamped into bucket 53. Never panics for any `usize`.
pub fn size_bucket(size: usize) -> usize {
    if size <= 65536 {
        let s = size.max(1);
        match class::size_class(s) {
            Some(c) => usize::from(c).min(class::NUM_CLASSES - 1),
            // `size_class` always returns `Some` for 1..=65536; keep the
            // fallback panic-free and in range regardless.
            None => class::NUM_CLASSES - 1,
        }
    } else {
        // size > 65536 => size >= 1, so `size - 1` cannot underflow.
        let ceil_log2 = usize::BITS - (size - 1).leading_zeros();
        let above = (ceil_log2 as usize).saturating_sub(17).min(9);
        class::NUM_CLASSES + above
    }
}

/// Map an alignment to a histogram alignment bucket in
/// `0..PROFILE_ALIGN_BUCKETS`.
///
/// Buckets: 0 `<=16`, 1 `17..=64`, 2 `65..=256`, 3 `257..=1024`, 4
/// `1025..=4096`, 5 `>4096`. Never panics (alignment 0 behaves like 1).
pub const fn align_bucket(align: usize) -> usize {
    if align <= 16 {
        0
    } else if align <= 64 {
        1
    } else if align <= 256 {
        2
    } else if align <= 1024 {
        3
    } else if align <= 4096 {
        4
    } else {
        5
    }
}

macro_rules! define_slow_counters {
    ($(($field:ident, $static:ident)),* $(,)?) => {
        /// Named slow-path counters. Every field is incremented at a real
        /// slow-path seam and is cumulative (committed + current thread).
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct SlowCounters {
            $(pub $field: u64,)*
        }

        impl SlowCounters {
            const fn zeroed() -> Self {
                Self { $($field: 0,)* }
            }

            #[cfg(feature = "profile")]
            fn add_assign(&mut self, other: &Self) {
                $(self.$field = self.$field.wrapping_add(other.$field);)*
            }

            #[cfg(feature = "profile")]
            fn is_zero(&self) -> bool {
                $(self.$field == 0)&&*
            }
        }

        #[cfg(feature = "profile")]
        mod committed_slow {
            use super::SlowCounters;
            use core::sync::atomic::{AtomicU64, Ordering};

            $(pub(super) static $static: AtomicU64 = AtomicU64::new(0);)*

            impl SlowCounters {
                pub(super) fn load_committed() -> Self {
                    Self { $($field: $static.load(Ordering::Relaxed),)* }
                }

                pub(super) fn commit_into_atomics(&self) {
                    $($static.fetch_add(self.$field, Ordering::Relaxed);)*
                }

                pub(super) fn clear_atomics() {
                    $($static.store(0, Ordering::Relaxed);)*
                }
            }
        }
    };
}

define_slow_counters! {
    (refill, SLOW_REFILL),
    (flush_slow, SLOW_FLUSH_SLOW),
    (flush_coldest, SLOW_FLUSH_COLDEST),
    (alloc_slow, SLOW_ALLOC_SLOW),
    (dealloc_overflow, SLOW_DEALLOC_OVERFLOW),
    (transfer_push, SLOW_TRANSFER_PUSH),
    (transfer_pop, SLOW_TRANSFER_POP),
    (central_lock, SLOW_CENTRAL_LOCK),
    (new_page, SLOW_NEW_PAGE),
    (page_unmap, SLOW_PAGE_UNMAP),
    (try_arm, SLOW_TRY_ARM),
    (large_cache_hit, SLOW_LARGE_CACHE_HIT),
    (large_cache_miss, SLOW_LARGE_CACHE_MISS),
    (large_cache_push, SLOW_LARGE_CACHE_PUSH),
    (large_bin_hit, SLOW_LARGE_BIN_HIT),
    (large_bin_miss, SLOW_LARGE_BIN_MISS),
    (huge_cache_hit, SLOW_HUGE_CACHE_HIT),
    (huge_cache_miss, SLOW_HUGE_CACHE_MISS),
    (huge_cache_evict, SLOW_HUGE_CACHE_EVICT),
    (huge_cache_push, SLOW_HUGE_CACHE_PUSH),
    (oom_purge, SLOW_OOM_PURGE),
    (purge_calls, SLOW_PURGE_CALLS),
    (purge_bytes, SLOW_PURGE_BYTES),
    (purge_warm_calls, SLOW_PURGE_WARM_CALLS),
    (purge_large_bin_calls, SLOW_PURGE_LARGE_BIN_CALLS),
    (thread_exit_drains, SLOW_THREAD_EXIT_DRAINS),
    (thread_exit_cached_bytes, SLOW_THREAD_EXIT_CACHED_BYTES),
    (small_page_alloc, SLOW_SMALL_PAGE_ALLOC),
    (small_page_free, SLOW_SMALL_PAGE_FREE),
    (big_alloc, SLOW_BIG_ALLOC),
    (big_alloc_zeroed, SLOW_BIG_ALLOC_ZEROED),
    (big_dealloc, SLOW_BIG_DEALLOC),
}

/// Histogram of qualifying allocation traffic. All fields are cumulative
/// since the last reset (merging committed totals with the calling thread's
/// live counters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapHistogram {
    pub alloc_counts: [u64; PROFILE_SIZE_BUCKETS],
    pub dealloc_counts: [u64; PROFILE_SIZE_BUCKETS],
    pub alloc_bytes: [u64; PROFILE_SIZE_BUCKETS],
    pub dealloc_bytes: [u64; PROFILE_SIZE_BUCKETS],
    pub align_counts: [u64; PROFILE_ALIGN_BUCKETS],
    pub realloc_count: u64,
    pub alloc_zeroed_count: u64,
    pub alloc_fail_count: u64,
    pub slow: SlowCounters,
}

impl HeapHistogram {
    const fn zeroed() -> Self {
        Self {
            alloc_counts: [0; PROFILE_SIZE_BUCKETS],
            dealloc_counts: [0; PROFILE_SIZE_BUCKETS],
            alloc_bytes: [0; PROFILE_SIZE_BUCKETS],
            dealloc_bytes: [0; PROFILE_SIZE_BUCKETS],
            align_counts: [0; PROFILE_ALIGN_BUCKETS],
            realloc_count: 0,
            alloc_zeroed_count: 0,
            alloc_fail_count: 0,
            slow: SlowCounters::zeroed(),
        }
    }

    #[cfg(feature = "profile")]
    fn add_assign(&mut self, other: &Self) {
        for i in 0..PROFILE_SIZE_BUCKETS {
            self.alloc_counts[i] = self.alloc_counts[i].wrapping_add(other.alloc_counts[i]);
            self.dealloc_counts[i] = self.dealloc_counts[i].wrapping_add(other.dealloc_counts[i]);
            self.alloc_bytes[i] = self.alloc_bytes[i].wrapping_add(other.alloc_bytes[i]);
            self.dealloc_bytes[i] = self.dealloc_bytes[i].wrapping_add(other.dealloc_bytes[i]);
        }
        for i in 0..PROFILE_ALIGN_BUCKETS {
            self.align_counts[i] = self.align_counts[i].wrapping_add(other.align_counts[i]);
        }
        self.realloc_count = self.realloc_count.wrapping_add(other.realloc_count);
        self.alloc_zeroed_count = self
            .alloc_zeroed_count
            .wrapping_add(other.alloc_zeroed_count);
        self.alloc_fail_count = self.alloc_fail_count.wrapping_add(other.alloc_fail_count);
        self.slow.add_assign(&other.slow);
    }

    #[cfg(feature = "profile")]
    fn is_zero(&self) -> bool {
        self.alloc_counts.iter().all(|&v| v == 0)
            && self.dealloc_counts.iter().all(|&v| v == 0)
            && self.alloc_bytes.iter().all(|&v| v == 0)
            && self.dealloc_bytes.iter().all(|&v| v == 0)
            && self.align_counts.iter().all(|&v| v == 0)
            && self.realloc_count == 0
            && self.alloc_zeroed_count == 0
            && self.alloc_fail_count == 0
            && self.slow.is_zero()
    }
}

impl Default for HeapHistogram {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Snapshot returned by [`snapshot_profile`]: histogram totals plus process /
/// thread diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileSnapshot {
    pub histogram: HeapHistogram,
    pub rss_bytes: Option<usize>,
    pub peak_rss_bytes: usize,
    pub cached_bytes_current_thread: usize,
    pub threads_committed: u64,
}

#[cfg(feature = "profile")]
mod imp {
    use super::*;
    use crate::stats;
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::thread_local;

    thread_local! {
        /// Per-thread counters. Const-initialised and without `Drop`, so the
        /// TLS remains accessible while the classical exit guard flushes it.
        static THREAD_PROFILE: UnsafeCell<HeapHistogram> =
            const { UnsafeCell::new(HeapHistogram::zeroed()) };
    }

    static ALLOC_COUNTS: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    static DEALLOC_COUNTS: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    static ALLOC_BYTES: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    static DEALLOC_BYTES: [AtomicU64; PROFILE_SIZE_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_SIZE_BUCKETS];
    static ALIGN_COUNTS: [AtomicU64; PROFILE_ALIGN_BUCKETS] =
        [const { AtomicU64::new(0) }; PROFILE_ALIGN_BUCKETS];
    static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static ALLOC_ZEROED_COUNT: AtomicU64 = AtomicU64::new(0);
    static ALLOC_FAIL_COUNT: AtomicU64 = AtomicU64::new(0);
    static THREADS_COMMITTED: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(super) fn bump_local(f: impl FnOnce(&mut HeapHistogram)) {
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: `THREAD_PROFILE` is this thread's private TLS cell.
            // Profile hooks never allocate, lock, panic, or re-enter, so no
            // other reference to the cell can be live here.
            let h = unsafe { &mut *cell.get() };
            f(h);
        });
    }

    pub(super) fn heap_histogram() -> HeapHistogram {
        let mut out = HeapHistogram::zeroed();
        for i in 0..PROFILE_SIZE_BUCKETS {
            out.alloc_counts[i] = ALLOC_COUNTS[i].load(Ordering::Relaxed);
            out.dealloc_counts[i] = DEALLOC_COUNTS[i].load(Ordering::Relaxed);
            out.alloc_bytes[i] = ALLOC_BYTES[i].load(Ordering::Relaxed);
            out.dealloc_bytes[i] = DEALLOC_BYTES[i].load(Ordering::Relaxed);
        }
        for i in 0..PROFILE_ALIGN_BUCKETS {
            out.align_counts[i] = ALIGN_COUNTS[i].load(Ordering::Relaxed);
        }
        out.realloc_count = REALLOC_COUNT.load(Ordering::Relaxed);
        out.alloc_zeroed_count = ALLOC_ZEROED_COUNT.load(Ordering::Relaxed);
        out.alloc_fail_count = ALLOC_FAIL_COUNT.load(Ordering::Relaxed);
        out.slow = SlowCounters::load_committed();
        if let Ok(local) = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: copy of this thread's own TLS state; no other reference
            // to the cell is live on this thread.
            unsafe { *cell.get() }
        }) {
            out.add_assign(&local);
        }
        out
    }

    pub(super) fn snapshot_profile() -> ProfileSnapshot {
        ProfileSnapshot {
            histogram: heap_histogram(),
            rss_bytes: stats::current_rss_bytes(),
            peak_rss_bytes: stats::peak_rss_bytes(),
            cached_bytes_current_thread: crate::classical::cached_bytes_current_thread(),
            threads_committed: THREADS_COMMITTED.load(Ordering::Relaxed),
        }
    }

    fn commit_local() {
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no other reference is live.
            let h = unsafe { &mut *cell.get() };
            if !h.is_zero() {
                for i in 0..PROFILE_SIZE_BUCKETS {
                    let ac = h.alloc_counts[i];
                    if ac != 0 {
                        ALLOC_COUNTS[i].fetch_add(ac, Ordering::Relaxed);
                    }
                    let dc = h.dealloc_counts[i];
                    if dc != 0 {
                        DEALLOC_COUNTS[i].fetch_add(dc, Ordering::Relaxed);
                    }
                    let ab = h.alloc_bytes[i];
                    if ab != 0 {
                        ALLOC_BYTES[i].fetch_add(ab, Ordering::Relaxed);
                    }
                    let db = h.dealloc_bytes[i];
                    if db != 0 {
                        DEALLOC_BYTES[i].fetch_add(db, Ordering::Relaxed);
                    }
                }
                for i in 0..PROFILE_ALIGN_BUCKETS {
                    let a = h.align_counts[i];
                    if a != 0 {
                        ALIGN_COUNTS[i].fetch_add(a, Ordering::Relaxed);
                    }
                }
                if h.realloc_count != 0 {
                    REALLOC_COUNT.fetch_add(h.realloc_count, Ordering::Relaxed);
                }
                if h.alloc_zeroed_count != 0 {
                    ALLOC_ZEROED_COUNT.fetch_add(h.alloc_zeroed_count, Ordering::Relaxed);
                }
                if h.alloc_fail_count != 0 {
                    ALLOC_FAIL_COUNT.fetch_add(h.alloc_fail_count, Ordering::Relaxed);
                }
                h.slow.commit_into_atomics();
                *h = HeapHistogram::zeroed();
            }
            THREADS_COMMITTED.fetch_add(1, Ordering::Relaxed);
        });
    }

    pub(super) fn flush_profile_thread() {
        commit_local();
    }

    pub(super) fn reset_profile() {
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
        let _ = THREAD_PROFILE.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no other reference is live.
            let h = unsafe { &mut *cell.get() };
            *h = HeapHistogram::zeroed();
        });
    }
}

#[cfg(not(feature = "profile"))]
mod imp {
    use super::*;

    pub(super) fn heap_histogram() -> HeapHistogram {
        HeapHistogram::zeroed()
    }

    pub(super) fn snapshot_profile() -> ProfileSnapshot {
        ProfileSnapshot::default()
    }

    pub(super) fn flush_profile_thread() {}

    pub(super) fn reset_profile() {}
}

/// Histogram snapshot merged from committed totals and the calling thread's
/// live counters. Returns all zeros when the `profile` feature is disabled.
pub fn heap_histogram() -> HeapHistogram {
    imp::heap_histogram()
}

/// Full profile snapshot. Returns `ProfileSnapshot::default()` when the
/// `profile` feature is disabled.
pub fn snapshot_profile() -> ProfileSnapshot {
    imp::snapshot_profile()
}

/// Commit the calling thread's local counters into the process-wide totals and
/// reset its local counters. Increments `threads_committed`. No-op when the
/// `profile` feature is disabled or during TLS teardown.
pub fn flush_profile_thread() {
    imp::flush_profile_thread();
}

/// Zero the committed process-wide totals and the calling thread's local
/// counters.
///
/// Other live threads keep their unflushed local counters until they flush or
/// exit (documented caveat). No-op when the `profile` feature is disabled.
pub fn reset_profile() {
    imp::reset_profile();
}

/// Internal: flush the calling thread's profile on thread exit (called by the
/// classical exit guard after draining caches).
#[cfg(feature = "profile")]
#[inline]
pub(crate) fn flush_current_thread_on_exit() {
    imp::flush_profile_thread();
}

/// Internal: clear committed totals and the current thread's local counters in
/// a `fork()` child. Called from the Linux `pthread_atfork` child handler;
/// touches atomics and TLS only, never allocates or locks. The parent process
/// is unaffected (copy-on-write).
#[cfg(feature = "profile")]
#[inline]
pub(crate) fn fork_reset_child() {
    imp::reset_profile();
}

#[cfg(feature = "profile")]
mod hooks {
    #![allow(dead_code)] // individual hooks are compiled only in feature subsets

    use super::imp::bump_local;
    use super::{align_bucket, size_bucket};

    #[inline(always)]
    pub(crate) fn note_alloc(size: usize, align: usize) {
        let sb = size_bucket(size);
        let ab = align_bucket(align);
        bump_local(|h| {
            h.alloc_counts[sb] = h.alloc_counts[sb].wrapping_add(1);
            h.alloc_bytes[sb] = h.alloc_bytes[sb].wrapping_add(size as u64);
            h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
        });
    }

    #[inline(always)]
    pub(crate) fn note_dealloc(size: usize) {
        let sb = size_bucket(size);
        bump_local(|h| {
            h.dealloc_counts[sb] = h.dealloc_counts[sb].wrapping_add(1);
            h.dealloc_bytes[sb] = h.dealloc_bytes[sb].wrapping_add(size as u64);
        });
    }

    #[inline(always)]
    pub(crate) fn note_alloc_fail() {
        bump_local(|h| {
            h.alloc_fail_count = h.alloc_fail_count.wrapping_add(1);
        });
    }

    #[inline(always)]
    pub(crate) fn note_alloc_zeroed(size: usize, align: usize, success: bool) {
        if !success {
            note_alloc_fail();
            return;
        }
        let sb = size_bucket(size);
        let ab = align_bucket(align);
        bump_local(|h| {
            h.alloc_counts[sb] = h.alloc_counts[sb].wrapping_add(1);
            h.alloc_bytes[sb] = h.alloc_bytes[sb].wrapping_add(size as u64);
            h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
            h.alloc_zeroed_count = h.alloc_zeroed_count.wrapping_add(1);
        });
    }

    #[inline(always)]
    pub(crate) fn note_realloc_success(old_size: usize, new_size: usize, align: usize) {
        let old_b = size_bucket(old_size);
        let new_b = size_bucket(new_size);
        let ab = align_bucket(align);
        let transition = old_size != new_size || old_b != new_b;
        bump_local(|h| {
            h.realloc_count = h.realloc_count.wrapping_add(1);
            if transition {
                h.dealloc_counts[old_b] = h.dealloc_counts[old_b].wrapping_add(1);
                h.dealloc_bytes[old_b] = h.dealloc_bytes[old_b].wrapping_add(old_size as u64);
                h.alloc_counts[new_b] = h.alloc_counts[new_b].wrapping_add(1);
                h.alloc_bytes[new_b] = h.alloc_bytes[new_b].wrapping_add(new_size as u64);
                h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
            }
        });
    }

    #[inline(always)]
    pub(crate) fn note_realloc_null_success() {
        bump_local(|h| {
            h.realloc_count = h.realloc_count.wrapping_add(1);
        });
    }

    #[inline(always)]
    pub(crate) fn note_realloc_fail() {
        note_alloc_fail();
    }

    macro_rules! slow_inc_fns {
        ($(($fn_name:ident, $field:ident)),* $(,)?) => {
            $(
                #[inline(always)]
                pub(crate) fn $fn_name() {
                    bump_local(|h| {
                        h.slow.$field = h.slow.$field.wrapping_add(1);
                    });
                }
            )*
        };
    }

    slow_inc_fns! {
        (note_refill, refill),
        (note_flush_slow, flush_slow),
        (note_flush_coldest, flush_coldest),
        (note_alloc_slow, alloc_slow),
        (note_dealloc_overflow, dealloc_overflow),
        (note_transfer_push, transfer_push),
        (note_transfer_pop, transfer_pop),
        (note_central_lock, central_lock),
        (note_new_page, new_page),
        (note_page_unmap, page_unmap),
        (note_try_arm, try_arm),
        (note_large_cache_hit, large_cache_hit),
        (note_large_cache_miss, large_cache_miss),
        (note_large_cache_push, large_cache_push),
        (note_large_bin_hit, large_bin_hit),
        (note_large_bin_miss, large_bin_miss),
        (note_huge_cache_hit, huge_cache_hit),
        (note_huge_cache_miss, huge_cache_miss),
        (note_huge_cache_evict, huge_cache_evict),
        (note_huge_cache_push, huge_cache_push),
        (note_oom_purge, oom_purge),
        (note_purge_call, purge_calls),
        (note_purge_warm_call, purge_warm_calls),
        (note_purge_large_bin_call, purge_large_bin_calls),
        (note_thread_exit_drains, thread_exit_drains),
        (note_small_page_alloc, small_page_alloc),
        (note_small_page_free, small_page_free),
        (note_big_alloc, big_alloc),
        (note_big_alloc_zeroed, big_alloc_zeroed),
        (note_big_dealloc, big_dealloc),
    }

    #[inline(always)]
    pub(crate) fn note_purge_bytes(bytes: usize) {
        bump_local(|h| {
            h.slow.purge_bytes = h.slow.purge_bytes.wrapping_add(bytes as u64);
        });
    }

    #[inline(always)]
    pub(crate) fn note_thread_exit_cached_bytes(bytes: usize) {
        bump_local(|h| {
            h.slow.thread_exit_cached_bytes =
                h.slow.thread_exit_cached_bytes.wrapping_add(bytes as u64);
        });
    }
}

#[cfg(feature = "profile")]
pub(crate) use hooks::*;
