//! Global allocator statistics and process RSS helpers.
//!
//! Accounting is a **compile-time** decision: the counters exist only when the
//! `stats` cargo feature is enabled (or under `cfg(test)`, so the crate's own
//! unit tests always exercise the real counters). Without the feature every
//! `note_alloc`/`note_dealloc` call compiles to nothing and `heap_stats()`
//! reports zeros — see [`stats_enabled`].
//!
//! `total_allocated`/`total_deallocated` count *operations*, not bytes.
//!
//! ## `stats` v2: per-thread batched counters
//!
//! When enabled, each thread accumulates deltas in non-atomic thread-local
//! counters and flushes them in batches into cache-line-padded global atomics.
//! A thread flushes once its batch *score* reaches 64, where every operation
//! adds 1 point and every full KiB of touched bytes adds one more point (a
//! single point per operation, so a thread that only moves small blocks flushes
//! every 64 operations; a thread moving 1 KiB blocks flushes every ~32). The
//! score therefore bounds both the buffered operation count and the buffered
//! byte volume at roughly 64 KiB, and any remaining deltas are flushed on
//! thread exit.
//!
//! Visibility semantics:
//!
//! * On the calling thread, `heap_stats()` merges global totals with that
//!   thread's own unflushed local deltas, so same-thread deltas are exact.
//! * Deltas buffered by **other** live threads become visible only after they
//!   flush (at most every 64 score points, and on thread exit). After all
//!   worker threads have exited/been joined, global counters are exact and
//!   balanced churn returns `live_bytes`/`live_allocations` to their pre-churn
//!   values.
//! * A snapshot taken while other threads are actively allocating/freeing is
//!   eventually consistent across fields; other threads' unflushed net gauge
//!   drift is bounded by roughly `threads * 64 KiB` (plus at most one in-flight
//!   hook call) and `threads * 64` operations.
//!
//! Note for integrators: `cfg(test)` is only set for the crate's own unit tests,
//! not for integration tests under `tests/`. Those see accounting disabled
//! unless they are run with `--features stats`; gate assertions on
//! [`stats_enabled`].
//!
//! RSS helpers are deliberately **not** gated: they are diagnostic functions
//! called a handful of times per process (never per allocation), so removing
//! them would only break callers without buying any hot-path speed.

mod imp;
mod rss;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
use imp::*;
#[allow(unused_imports)]
use rss::*;
#[allow(unused_imports)]
#[cfg(test)]
use tests::*;

// Original public surface.
pub use imp::heap_stats;
pub use imp::reset_stats;
pub use imp::stats_enabled;
pub use imp::HeapStats;
pub use rss::current_rss_bytes;
pub use rss::peak_rss_bytes;
#[cfg(test)]
pub(crate) use rss::TEST_STATS_LOCK;

#[cfg(any(feature = "stats", test))]
pub(crate) use imp::engine::{note_alloc, note_dealloc, note_realloc};
#[cfg(not(any(feature = "stats", test)))]
pub(crate) use imp::stub::{note_alloc, note_dealloc, note_realloc};
