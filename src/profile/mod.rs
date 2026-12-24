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

#[macro_use]
mod buckets;
mod histogram;
#[macro_use]
mod imp;
#[macro_use]
#[cfg(feature = "profile")]
mod hooks;

#[allow(unused_imports)]
use buckets::*;
#[allow(unused_imports)]
use histogram::*;
#[cfg(feature = "profile")]
#[allow(unused_imports)]
use hooks::*;
#[allow(unused_imports)]
use imp::*;

// Original public surface.
pub use buckets::align_bucket;
pub use buckets::profile_enabled;
pub use buckets::size_bucket;
pub use buckets::SlowCounters;
pub use buckets::PROFILE_ALIGN_BUCKETS;
pub use buckets::PROFILE_SIZE_BUCKETS;
pub use histogram::bucket_range_label;
pub use histogram::total_alloc_count;
pub use histogram::DerivedMetrics;
pub use histogram::HeapHistogram;
pub use histogram::ProfileSnapshot;
#[cfg(feature = "profile")]
pub(crate) use imp::flush_current_thread_on_exit;
pub use imp::flush_profile_thread;
#[cfg(all(feature = "profile", target_os = "linux", not(miri)))]
pub(crate) use imp::fork_reset_child;
pub use imp::heap_histogram;
pub use imp::reset_profile;
pub use imp::snapshot_profile;

#[cfg(feature = "profile")]
pub(crate) use hooks::*;
