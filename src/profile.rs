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
//! * `reset_profile()` zeroes the committed totals and advances a global
//!   `PROFILE_EPOCH`; other live threads lazily discard their unflushed
//!   pre-reset local histograms the next time they touch their local profile
//!   (any hook, `flush_profile_thread`, or snapshot on that thread) and start
//!   fresh from the new epoch;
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

            /// `(field_name, value)` pairs for all slow-path counters.
            pub fn as_pairs(&self) -> Vec<(&'static str, u64)> {
                vec![$( (stringify!($field), self.$field), )*]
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



                pub(super) fn clear_atomics() {
                    $($static.store(0, Ordering::Relaxed);)*
                }

                pub(super) fn commit_into_atomics_signed(&self, add: bool) {
                    $(
                        if self.$field != 0 {
                            if add {
                                $static.fetch_add(self.$field, Ordering::Relaxed);
                            } else {
                                $static.fetch_sub(self.$field, Ordering::Relaxed);
                            }
                        }
                    )*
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

/// Total number of logged allocations across all size buckets.
pub fn total_alloc_count(h: &HeapHistogram) -> u64 {
    h.alloc_counts.iter().sum()
}

/// Human-readable byte-range label for histogram bucket `b` in
/// `0..PROFILE_SIZE_BUCKETS` (out-of-range indices get `"bucket N"`).
pub fn bucket_range_label(bucket: usize) -> String {
    if bucket < class::NUM_CLASSES {
        let lo = if bucket == 0 {
            1
        } else {
            class::class_size(bucket - 1) + 1
        };
        let hi = class::class_size(bucket);
        format!("{lo}..={hi} B")
    } else if bucket < PROFILE_SIZE_BUCKETS {
        let k = bucket - class::NUM_CLASSES;
        let lo = 65536u64 << k;
        if k < 9 {
            let hi = 65536u64 << (k + 1);
            format!("{}..={} B", lo + 1, hi)
        } else {
            format!(">{} B (clamped)", lo)
        }
    } else {
        format!("bucket {bucket}")
    }
}

/// Internal-fragmentation and rate metrics derived from a [`HeapHistogram`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DerivedMetrics {
    pub alloc_count: u64,
    pub alloc_bytes: u64,
    pub dealloc_count: u64,
    pub dealloc_bytes: u64,
    /// `alloc_bytes - dealloc_bytes` saturating at 0 (cumulative window net).
    pub est_net_bytes: u64,
    pub est_net_allocs: u64,
    /// Class-rounded capacity for class buckets `0..44` plus requested bytes
    /// for the large log2 buckets (`44..54`).
    pub capacity_bytes: u64,
    pub internal_frag_bytes: u64,
    pub internal_frag_pct: f64,
    pub large_cache_hit_rate: f64,
    pub large_bin_hit_rate: f64,
    pub huge_cache_hit_rate: f64,
    pub refills_per_1k_allocs: f64,
    pub central_locks_per_1k_allocs: f64,
    pub alloc_slow_rate: f64,
}

fn ratio(num: u64, den: u64) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

impl HeapHistogram {
    /// Compute totals, estimated net live bytes, internal fragmentation and
    /// derived slow-path rates. Division by zero yields `0.0`.
    pub fn derived_metrics(&self) -> DerivedMetrics {
        let alloc_count: u64 = self.alloc_counts.iter().sum();
        let dealloc_count: u64 = self.dealloc_counts.iter().sum();
        let alloc_bytes: u64 = self.alloc_bytes.iter().sum();
        let dealloc_bytes: u64 = self.dealloc_bytes.iter().sum();
        let mut capacity_bytes = 0u64;
        for (b, &cnt) in self
            .alloc_counts
            .iter()
            .take(class::NUM_CLASSES.min(PROFILE_SIZE_BUCKETS))
            .enumerate()
        {
            capacity_bytes =
                capacity_bytes.wrapping_add(cnt.saturating_mul(class::class_size(b) as u64));
        }
        for &bytes in self
            .alloc_bytes
            .iter()
            .take(PROFILE_SIZE_BUCKETS)
            .skip(class::NUM_CLASSES)
        {
            capacity_bytes = capacity_bytes.wrapping_add(bytes);
        }
        let internal_frag_bytes = capacity_bytes.saturating_sub(alloc_bytes);
        let s = &self.slow;
        DerivedMetrics {
            alloc_count,
            alloc_bytes,
            dealloc_count,
            dealloc_bytes,
            est_net_bytes: alloc_bytes.saturating_sub(dealloc_bytes),
            est_net_allocs: alloc_count.saturating_sub(dealloc_count),
            capacity_bytes,
            internal_frag_bytes,
            internal_frag_pct: 100.0 * ratio(internal_frag_bytes, capacity_bytes),
            large_cache_hit_rate: ratio(s.large_cache_hit, s.large_cache_hit + s.large_cache_miss),
            large_bin_hit_rate: ratio(s.large_bin_hit, s.large_bin_hit + s.large_bin_miss),
            huge_cache_hit_rate: ratio(s.huge_cache_hit, s.huge_cache_hit + s.huge_cache_miss),
            refills_per_1k_allocs: 1000.0 * ratio(s.refill, alloc_count),
            central_locks_per_1k_allocs: 1000.0 * ratio(s.central_lock, alloc_count),
            alloc_slow_rate: ratio(s.alloc_slow, alloc_count),
        }
    }

    /// Up to 10 hottest buckets as `(bucket_index, alloc_count)` sorted by
    /// descending `alloc_count` (ties broken by ascending bucket index).
    pub fn top_size_classes(&self) -> Vec<(usize, u64)> {
        let mut v: Vec<(usize, u64)> = (0..PROFILE_SIZE_BUCKETS)
            .map(|b| (b, self.alloc_counts[b]))
            .filter(|&(_, c)| c != 0)
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(10);
        v
    }

    /// Human-readable multi-line report (see [`ProfileSnapshot::format_summary`]).
    pub fn format_summary(&self) -> String {
        write_summary(self, None)
    }

    /// Write tab-separated `section\tmetric\tvalue` rows with a header line.
    /// Every value column is numeric (integer or decimal) and contains no tabs
    /// or newlines. Pure `std::io`, no external dependencies.
    pub fn write_tsv<W: std::io::Write>(&self, w: &mut W) -> std::io::Result<()> {
        write_tsv(self, None, w)
    }
}

impl core::fmt::Display for HeapHistogram {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.format_summary())
    }
}

fn write_summary(h: &HeapHistogram, snap: Option<&ProfileSnapshot>) -> String {
    use std::fmt::Write;
    let m = h.derived_metrics();
    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "== yimalloc profile summary ==");
    let _ = writeln!(out, "-- totals --");
    let _ = writeln!(out, "alloc_count: {}", m.alloc_count);
    let _ = writeln!(out, "alloc_bytes: {}", m.alloc_bytes);
    let _ = writeln!(out, "dealloc_count: {}", m.dealloc_count);
    let _ = writeln!(out, "dealloc_bytes: {}", m.dealloc_bytes);
    let _ = writeln!(out, "realloc_count: {}", h.realloc_count);
    let _ = writeln!(out, "alloc_zeroed_count: {}", h.alloc_zeroed_count);
    let _ = writeln!(out, "alloc_fail_count: {}", h.alloc_fail_count);
    let _ = writeln!(out, "est_net_live_bytes: {}", m.est_net_bytes);
    let _ = writeln!(out, "est_net_live_allocs: {}", m.est_net_allocs);
    let _ = writeln!(out, "-- fragmentation --");
    let _ = writeln!(out, "capacity_bytes: {}", m.capacity_bytes);
    let _ = writeln!(out, "internal_frag_bytes: {}", m.internal_frag_bytes);
    let _ = writeln!(out, "internal_frag_pct: {:.2}%", m.internal_frag_pct);
    let _ = writeln!(out, "-- rates --");
    let _ = writeln!(out, "large_cache_hit_rate: {:.4}", m.large_cache_hit_rate);
    let _ = writeln!(out, "large_bin_hit_rate: {:.4}", m.large_bin_hit_rate);
    let _ = writeln!(out, "huge_cache_hit_rate: {:.4}", m.huge_cache_hit_rate);
    let _ = writeln!(out, "refills_per_1k_allocs: {:.3}", m.refills_per_1k_allocs);
    let _ = writeln!(
        out,
        "central_locks_per_1k_allocs: {:.3}",
        m.central_locks_per_1k_allocs
    );
    let _ = writeln!(out, "alloc_slow_rate: {:.4}", m.alloc_slow_rate);
    let _ = writeln!(out, "-- top size classes --");
    for (rank, (b, count)) in h.top_size_classes().iter().enumerate() {
        let _ = writeln!(
            out,
            "#{} bucket={} range=\"{}\" allocs={}",
            rank + 1,
            b,
            bucket_range_label(*b),
            count
        );
    }
    let _ = writeln!(out, "-- slow counters --");
    for (name, val) in h.slow.as_pairs() {
        let _ = writeln!(out, "{}: {}", name, val);
    }
    if let Some(s) = snap {
        let _ = writeln!(out, "-- diagnostics --");
        let _ = writeln!(out, "rss_bytes: {}", s.rss_bytes.unwrap_or(0));
        let _ = writeln!(out, "peak_rss_bytes: {}", s.peak_rss_bytes);
        let _ = writeln!(
            out,
            "cached_bytes_current_thread: {}",
            s.cached_bytes_current_thread
        );
        let _ = writeln!(out, "threads_committed: {}", s.threads_committed);
    }
    out
}

fn write_tsv<W: std::io::Write>(
    h: &HeapHistogram,
    snap: Option<&ProfileSnapshot>,
    w: &mut W,
) -> std::io::Result<()> {
    let m = h.derived_metrics();
    writeln!(w, "section\tmetric\tvalue")?;
    for (k, v) in [
        ("alloc_count", m.alloc_count),
        ("alloc_bytes", m.alloc_bytes),
        ("dealloc_count", m.dealloc_count),
        ("dealloc_bytes", m.dealloc_bytes),
        ("realloc_count", h.realloc_count),
        ("alloc_zeroed_count", h.alloc_zeroed_count),
        ("alloc_fail_count", h.alloc_fail_count),
        ("est_net_live_bytes", m.est_net_bytes),
        ("est_net_live_allocs", m.est_net_allocs),
        ("capacity_bytes", m.capacity_bytes),
        ("internal_frag_bytes", m.internal_frag_bytes),
    ] {
        writeln!(w, "total\t{k}\t{v}")?;
    }
    writeln!(w, "rate\tinternal_frag_pct\t{:.6}", m.internal_frag_pct)?;
    for (k, v) in [
        ("large_cache_hit_rate", m.large_cache_hit_rate),
        ("large_bin_hit_rate", m.large_bin_hit_rate),
        ("huge_cache_hit_rate", m.huge_cache_hit_rate),
        ("refills_per_1k_allocs", m.refills_per_1k_allocs),
        ("central_locks_per_1k_allocs", m.central_locks_per_1k_allocs),
        ("alloc_slow_rate", m.alloc_slow_rate),
    ] {
        writeln!(w, "rate\t{k}\t{v:.6}")?;
    }
    for (i, &count) in h
        .align_counts
        .iter()
        .take(PROFILE_ALIGN_BUCKETS)
        .enumerate()
    {
        writeln!(w, "align\talign_counts.{i}\t{count}")?;
    }
    for b in 0..PROFILE_SIZE_BUCKETS {
        writeln!(w, "bucket\talloc_count.{b}\t{}", h.alloc_counts[b])?;
        writeln!(w, "bucket\talloc_bytes.{b}\t{}", h.alloc_bytes[b])?;
        writeln!(w, "bucket\tdealloc_count.{b}\t{}", h.dealloc_counts[b])?;
        writeln!(w, "bucket\tdealloc_bytes.{b}\t{}", h.dealloc_bytes[b])?;
    }
    for (rank, (b, count)) in h.top_size_classes().iter().enumerate() {
        writeln!(w, "top\trank{}_b{b}\t{count}", rank + 1)?;
    }
    for (name, val) in h.slow.as_pairs() {
        writeln!(w, "slow\t{name}\t{val}")?;
    }
    if let Some(s) = snap {
        writeln!(w, "diag\trss_bytes\t{}", s.rss_bytes.unwrap_or(0))?;
        writeln!(w, "diag\tpeak_rss_bytes\t{}", s.peak_rss_bytes)?;
        writeln!(
            w,
            "diag\tcached_bytes_current_thread\t{}",
            s.cached_bytes_current_thread
        )?;
        writeln!(w, "diag\tthreads_committed\t{}", s.threads_committed)?;
    }
    Ok(())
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

impl ProfileSnapshot {
    /// Format a human-readable multi-line report covering totals, estimated
    /// internal fragmentation, derived slow-path rates, the top-10 hottest
    /// size classes (with byte ranges), all slow counters and process/thread
    /// diagnostics.
    pub fn format_summary(&self) -> String {
        write_summary(&self.histogram, Some(self))
    }

    /// Write tab-separated `section\tmetric\tvalue` rows (with header row
    /// `section\tmetric\tvalue`) to `w`. Every value in column 3 is numeric;
    /// no external dependencies are used. Row layout:
    ///
    /// * `total` (11 rows): totals and estimated net live / fragmentation byte counts
    /// * `rate` (7 rows): `internal_frag_pct` plus 6 cache/refill/lock rates
    /// * `align` (`PROFILE_ALIGN_BUCKETS` rows): alignment histogram counts
    /// * `bucket` (`4 * PROFILE_SIZE_BUCKETS` rows): per-bucket alloc/dealloc counts and bytes
    /// * `top` (up to 10 rows): hottest buckets (`rank{R}_b{B}` metric)
    /// * `slow` (one per [`SlowCounters`] field): slow-path counter totals
    /// * `diag` (4 rows): `rss_bytes` (0 if unknown), `peak_rss_bytes`, `cached_bytes_current_thread`, `threads_committed`
    pub fn write_tsv<W: std::io::Write>(&self, w: &mut W) -> std::io::Result<()> {
        write_tsv(&self.histogram, Some(self), w)
    }
}

impl core::fmt::Display for ProfileSnapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.format_summary())
    }
}

#[cfg(feature = "profile")]
mod imp {
    use super::*;
    use crate::stats;
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::thread_local;

    struct LocalProfile {
        hist: HeapHistogram,
        epoch: u64,
    }

    thread_local! {
        /// Per-thread counters + epoch. Const-initialised and without `Drop`,
        /// so the TLS remains accessible while the classical exit guard flushes it.
        static THREAD_PROFILE: UnsafeCell<LocalProfile> = const {
            UnsafeCell::new(LocalProfile {
                hist: HeapHistogram::zeroed(),
                epoch: 0,
            })
        };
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
    /// Global profile epoch. Even values are active epochs; odd values mean a
    /// reset is currently zeroing the committed global totals. Using a pure
    /// atomic (no `Mutex`) keeps `reset_profile()` and the fork child handler
    /// deadlock-free even if `fork()` happens during a reset on another thread.
    static PROFILE_EPOCH: AtomicU64 = AtomicU64::new(2);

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
    pub(super) fn bump_local(f: impl FnOnce(&mut HeapHistogram)) {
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

    pub(super) fn heap_histogram() -> HeapHistogram {
        let mut out = HeapHistogram::zeroed();
        let epoch = load_even_epoch();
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
            // SAFETY: this thread's own TLS cell; no other reference is live.
            let t = unsafe { &mut *cell.get() };
            local_matches_epoch(t, epoch);
            t.hist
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
        for i in 0..PROFILE_ALIGN_BUCKETS {
            apply!(ALIGN_COUNTS[i], h.align_counts[i]);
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

    pub(super) fn flush_profile_thread() {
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

    pub(super) fn reset_profile() {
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
    pub(super) fn fork_reset() {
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
/// counters, and advance the global profile epoch.
///
/// Other live threads discard their unflushed pre-reset local counters the next
/// time they touch their local profile (next allocation hook, explicit
/// `flush_profile_thread()`, or `heap_histogram()`/`snapshot_profile()` call on
/// that thread), so pre-reset unflushed activity does not pollute post-reset
/// counts. Concurrent flushes that straddle a reset roll back their deltas.
/// No-op when the `profile` feature is disabled.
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
/// touches atomics and TLS only, never allocates, locks, or spins on another
/// thread's epoch. The parent process is unaffected (copy-on-write).
#[cfg(all(feature = "profile", target_os = "linux", not(miri)))]
#[inline]
pub(crate) fn fork_reset_child() {
    imp::fork_reset();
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
