// `allocator_api` was partially stabilized in Rust 1.100 (the `Allocator` trait
// and friends used here are stable there), so on recent toolchains this
// `feature(...)` attribute is only needed for older Nightly compilers. Keep it
// gated for compatibility and silence the `stable_features` transition lint
// that fires when the feature is already stable.
#![cfg_attr(feature = "allocator-api", allow(stable_features))]
#![cfg_attr(feature = "allocator-api", feature(allocator_api))]

//! A pure-Rust general-purpose allocator with a classical size-class baseline
//! and feature-gated experimental designs.
//!
//! Routing rule (single source of truth):
//! - Requests with `size <= 16384` and `align <= 16` use the highest-precedence
//!   enabled experiment (falling back to `classical` on capacity exhaustion),
//!   or `classical` when no experiment is enabled.
//! - Requests with `align > 16` whose rounded size `<= 16384` route directly
//!   to `classical` via `class::class_for_layout` (classical pages align every
//!   block of class `c` to `class_align(c)`).
//! - Everything larger routes to the big-object path backed by `src/os.rs`
//!   (direct Linux `mmap` / `madvise` / `mremap` segment pools on `x86_64` and
//!   `aarch64`, native Windows `VirtualAlloc` segments, or `std::alloc::System`
//!   elsewhere / under `--features system-backing`),
//!   avoiding recursion even when installed as `#[global_allocator]` or `LD_PRELOAD`.

pub mod buffer;
#[cfg(feature = "c-abi")]
pub mod cabi;
pub mod class;
pub mod classical;
pub mod control;
pub mod experimental;
pub(crate) mod os;
pub mod profile;
pub mod profiles;
pub mod stats;
pub(crate) mod sync;

#[cfg(feature = "allocator-api")]
mod allocator_api;

pub use buffer::{
    buffer_pool_stats, clear_buffer_pool, clear_buffer_pool_bytes, LocalBufPool, LocalPooledBuf,
    PoolStats, PooledBuf,
};
pub use control::{
    AdaptiveController, AllocatorController, BudgetPolicy, NoopController, PressureLevel,
    PurgeReport, ReclaimOutcome, ScopedThreadTrim, ThreadBudget, ThreadTrimReport, TrimPolicy,
    YimallocController,
};
pub use profile::{
    align_bucket, flush_profile_thread, heap_histogram, profile_enabled, reset_profile,
    size_bucket, snapshot_profile, HeapHistogram, ProfileSnapshot, SlowCounters,
    PROFILE_ALIGN_BUCKETS, PROFILE_SIZE_BUCKETS,
};
pub use profiles::{
    Balanced, EscapeAgent, FudChartsApp, FudChartsFootprint, HighThroughput, LowRss, ProfileSpec,
};
pub use stats::{
    current_rss_bytes, heap_stats, peak_rss_bytes, reset_stats, stats_enabled, HeapStats,
};

/// Release cached global memory back to the OS and return the number of bytes released.
///
/// Stages run from the highest-level cache to the lowest, and each stage is
/// ordered before the OS advice that reclaims the pages it frees. Stages 1 and 2
/// route through the registered profile hooks of any profile whose per-thread
/// cache has been armed (falling back to the default [`Yimalloc`] policy if no
/// cache has been armed yet), deduplicated by profile hook table so each
/// registered profile's policy is applied at most once:
///
/// 1. `classical::purge_central` drains the lock-free `TRANSFER` rings,
///    `central.chains`, `central.loose`, and each class's retained
///    `central.empty_page`, returning every block to its owning 64 KiB page and
///    unmapping pages that become fully empty.
/// 2. `os::purge_large_bins` releases every block retained in the global
///    `LARGE_BINS_ARR` bucket cache (12 bins, 48 MiB total / 8 MiB per bin)
///    through the normal `LargeSegmentPool` free path using the registered
///    profile's pool parameters.
/// 3. `os::purge_warm_pools` releases `HugeCache` extents (`1..=8 MiB`) and
///    issues `MADV_DONTNEED` for the dirty free slices of the small segment
///    pool and the dirty free granules of the large segment pool (only spans
///    whose every granule is free, so a live neighbour sharing a 16/64 KiB
///    kernel page is never discarded).
/// 4. Under `--features c-abi`, `cabi::purge_shards` returns empty `LARGE_MAP`
///    shards and shrinks sparse ones.
///
/// The returned value sums each stage's own count of bytes released (stage 1:
/// bytes unmapped; stage 2: bin bytes drained; stage 3: bytes advised + huge
/// extents unmapped; stage 4: map bytes unmapped). Stage 2 hands its blocks to
/// the segment pool that stage 3 then advises, so a span counted by both stages
/// appears twice: the value is an upper bound on the RSS reduction of one call,
/// not a measurement of it.
///
/// It is safe to call at any time and from any thread; concurrent allocators
/// keep working against the remaining pool state (every stage only takes state
/// that is provably unreferenced, or that the owning lock protects).
///
/// Explicitly NOT drained by this function:
/// - per-thread allocator caches: the calling thread's bins/spares and its
///   large-block slots stay cached (live threads release them on thread exit,
///   or explicitly via [`purge_current_thread`] / [`trim_current_thread`],
///   which drain or trim **only the calling thread's** cache). Retention is
///   bounded by the per-thread budgets (`TCACHE_BIN_BUDGET` / large budget),
///   observable via [`cached_bytes_current_thread`],
/// - any state owned by the experimental modules (`x-freelist`, `x-slab`,
///   `x-arena`, `x-bitmap`): they expose no page-return hook, so no
///   purge is attempted for them rather than faking one,
/// - the retained hysteresis segments of `SmallSegmentPool` and
///   `LargeSegmentPool` (`MAX_EMPTY_LARGE_SEGS` / one small segment) and the
///   resident allocator metadata (segment tables); these are bounded and part
///   of the allocator's working set. `HugeCache` is fully drained here, and
///   its normal 200 ms decay is lazy/allocation-driven (no background thread),
/// - standalone `mmap`ed allocations above 8 MiB, which are returned on free.
///
/// Because live per-thread caches keep their contents, a single call while
/// threads stay parked may return less than the process's total cached bytes.
/// Release cached global memory back to the OS with a structured per-stage report.
///
/// [`purge()`] delegates to this function and returns [`PurgeReport::total_upper_bound`].
pub fn purge_with_report() -> PurgeReport {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_call();
    // Highest-level caches first: pages they release fall back into the `os`
    // warm pools, which the final stage advises/unmaps in this same call. The
    // reverse order would leave those pages resident until the next `purge()`.
    let central_bytes = crate::classical::purge_central_active();
    // Stage 2 drains the global large-bin cache; stage 3 then advises the
    // granules it just returned to the warm pool, in this same call.
    let large_bin_bytes = active_purge_large_bins();
    let warm_pool_bytes = crate::os::purge_warm_pools();
    #[cfg(feature = "c-abi")]
    let cabi_map_bytes = crate::cabi::purge_shards();
    #[cfg(not(feature = "c-abi"))]
    let cabi_map_bytes = 0;
    let report = PurgeReport {
        central_bytes,
        large_bin_bytes,
        warm_pool_bytes,
        cabi_map_bytes,
    };
    #[cfg(feature = "profile")]
    crate::profile::note_purge_bytes(report.total_upper_bound());
    report
}

pub fn purge() -> usize {
    purge_with_report().total_upper_bound()
}

/// Purge the calling thread's allocator cache and return the bytes released.
///
/// Drains all small-class bins and spare batches and frees every cached
/// large-block slot back to the OS pool using the policy of the profile that
/// armed this thread's cache. Only the calling thread's per-thread cache is
/// touched: other live threads keep their caches, and [`purge()`] continues to
/// drain global central/large-bin/warm-pool caches independently.
///
/// The thread stays `ARMED`: its next allocation and deallocation reuse and
/// re-populate the cache normally. Returns `0` on threads whose cache has not
/// been armed (or was torn down on thread exit).
///
/// Typical async runtime integration (Tokio) is `on_thread_park`:
/// ```
/// # fn on_thread_park_hook() {
/// let released_bytes = yimalloc::purge_current_thread();
/// let _ = released_bytes;
/// # }
/// ```
pub fn purge_current_thread() -> usize {
    // SAFETY: wrapper is safe to call from any thread at any time; `classical`
    // reads `CURRENT_TC` via `try_with` and validates `state == ARMED` before
    // touching thread-local bins/slots. Blocks returned to central pools were
    // owned exclusively by this thread's cache, so no live user pointers alias.
    unsafe { crate::classical::purge_current_thread_impl() }
}

/// Trim the calling thread's allocator cache down to at most `max_bytes` (when
/// achievable) and return the number of cached bytes released.
///
/// Evicts cached large-block slots first (round-robin) and then coldest
/// non-empty small-class caches (oldest epoch first), keeping the thread
/// `ARMED` so subsequent allocations/deallocations work and re-cache normally.
/// Never touches other threads' caches and never sets the thread cache `DEAD`.
/// `trim_current_thread(0)` releases all cached blocks just like
/// [`purge_current_thread`], returning the bytes released.
pub fn trim_current_thread(max_bytes: usize) -> usize {
    // SAFETY: same guarantees as `purge_current_thread`; `max_bytes` only bounds
    // how many cached entries are released and cannot affect live blocks.
    unsafe { crate::classical::trim_current_thread_impl(max_bytes) }
}

/// Crate-level active-policy large-bin purge shared by `purge()` and `os.rs`'s
/// OOM reclaim path (`purge_cached_va_on_oom`).
pub(crate) fn active_purge_large_bins() -> usize {
    crate::classical::active_purge_large_bins()
}

/// Bytes currently retained in this thread's classical caches: small-class
/// `bins` + `spares` plus the large-block slots. Returns 0 on a thread whose
/// allocator cache is not armed, and is panic-free during TLS teardown.
///
/// Per-thread retention is bounded by `TCACHE_BIN_BUDGET` (256 KiB) for small
/// blocks and `TCACHE_LARGE_BUDGET` (1 MiB) for large blocks; the value may
/// briefly exceed the small-block budget by the active class currently being
/// freed into (at most one batch spare).
#[doc(hidden)]
pub fn cached_bytes_current_thread() -> usize {
    classical::cached_bytes_current_thread()
}

/// Register `pthread_atfork` handlers that serialize the allocator's internal
/// locks across `fork()`.
///
/// On Linux the crate registers these automatically from a process constructor
/// (`.init_array`), so `#[global_allocator]` users and `LD_PRELOAD` users are
/// covered without any setup. This function exists for static-library links
/// where the constructor object can be dropped, and is safe to call repeatedly:
/// registration happens at most once per process.
///
/// Returns `true` when the handlers are installed, `false` on platforms without
/// `pthread_atfork` or when registration failed. A `false` result does not
/// poison later calls: a failed or in-flight registration can be retried.
/// On the thread that is currently registering, a re-entrant call (e.g. from a
/// `malloc` inside `pthread_atfork`) returns `false` immediately and the outer
/// registration still completes normally.
pub fn install_fork_handlers() -> bool {
    fork_support::install()
}

/// True when the allocator's `pthread_atfork` handlers are registered.
///
/// On Linux they are normally installed by the crate's process constructor or
/// lazily on the first allocator slow path, so this is `false` only before the
/// allocator has been touched (or on platforms without `pthread_atfork`).
/// Useful for diagnostics in long-running processes that rely on `fork()`.
pub fn fork_handlers_installed() -> bool {
    fork_support::installed()
}

mod dispatch;
mod fork_support;
#[cfg(feature = "c-abi")]
pub(crate) use dispatch::try_realloc_in_place;
pub use dispatch::Yimalloc;
pub use dispatch::{benchmark_alloc, benchmark_dealloc, benchmark_realloc, with_allocator};
#[allow(unused_imports)]
pub(crate) use dispatch::{
    big_usable_size, global_alloc_for, global_alloc_zeroed_for, global_dealloc_for,
    global_realloc_for, has_experiment, raw_alloc, raw_alloc_for, raw_dealloc, raw_dealloc_for,
    route, Route, BIG_MAX,
};

#[cfg(test)]
mod tests {
    use super::*;
    use core::alloc::{GlobalAlloc, Layout};

    #[test]
    fn benchmark_round_trip_and_zero_size() {
        for &size in &[1usize, 16, 64, 100, 16384, 16385, 65536, 1048576] {
            for &align in &[1usize, 8, 16, 64, 4096] {
                let p = benchmark_alloc(size, align);
                assert!(!p.is_null(), "alloc failed size={size} align={align}");
                assert_eq!((p as usize) % align, 0, "bad alignment size={size}");
                // SAFETY: block has >= size writable bytes.
                unsafe { core::ptr::write_bytes(p, 0xa5, size.min(64)) };
                // SAFETY: `p` came from `benchmark_alloc(size, align)`.
                unsafe { benchmark_dealloc(p, size, align) };
            }
        }
        let p = benchmark_alloc(0, 8);
        assert!(!p.is_null());
        // SAFETY: `p` came from `benchmark_alloc(0, 8)`.
        unsafe { benchmark_dealloc(p, 0, 8) };
    }

    #[test]
    fn big_path_alignment_64k() {
        let p = benchmark_alloc(4096, 65536);
        assert!(!p.is_null());
        assert_eq!((p as usize) % 65536, 0);
        // SAFETY: block has >= 4096 writable bytes.
        unsafe { core::ptr::write_bytes(p, 0x33, 4096) };
        // SAFETY: `p` came from `benchmark_alloc(4096, 65536)`.
        unsafe { benchmark_dealloc(p, 4096, 65536) };
    }

    #[test]
    fn routing_table_representatives() {
        assert_eq!(route(16, 8) != Route::Classical, has_experiment());
        assert_eq!(route(16, 8), {
            #[cfg(feature = "hardening")]
            {
                Route::Classical
            }
            #[cfg(not(feature = "hardening"))]
            {
                route(16, 8)
            }
        });
        assert_eq!(route(64, 64), Route::Classical);
        assert_eq!(route(16385, 16), Route::Big);
        assert_eq!(route(16, 8192), Route::Classical);
        assert_eq!(route(16, 32768), Route::Big);
        assert_eq!(route(0, 16), Route::Classical);
    }

    #[test]
    fn purge_is_callable_and_idempotent() {
        let small = benchmark_alloc(64, 8);
        let large = benchmark_alloc(65536, 16);
        assert!(!small.is_null() && !large.is_null());
        // SAFETY: both pointers came from the matching benchmark_alloc calls.
        unsafe {
            benchmark_dealloc(small, 64, 8);
            benchmark_dealloc(large, 65536, 16);
        }
        // No exact-byte assertion: per-thread caches are intentionally retained,
        // and other test threads may populate the pools concurrently. The second
        // call is the idempotence check: nothing was allocated in between, so it
        // must not release a large amount.
        let _ = crate::purge();
        let second = crate::purge();
        let cap = 8 * 1024 * 1024;
        assert!(second <= cap, "second purge returned {second} bytes");
        // The allocator must keep working after its pools were drained.
        let p = benchmark_alloc(128, 16);
        assert!(!p.is_null());
        // SAFETY: `p` came from `benchmark_alloc(128, 16)`.
        unsafe { benchmark_dealloc(p, 128, 16) };
    }

    #[test]
    fn big_realloc_prefers_in_place_over_large_cache() {
        // Populate the thread's large cache with a 128 KiB block, then allocate
        // a fresh standalone 2 MiB block (> LARGE_POOL_MAX so mremap grows/shrinks
        // strictly in place at identical addresses when direct Linux VM is active
        // and hardening relocation is disabled).
        let cached_layout = Layout::from_size_align(128 * 1024, 16).unwrap();
        let cached = unsafe { Yimalloc.alloc(cached_layout) };
        assert!(!cached.is_null());
        unsafe { Yimalloc.dealloc(cached, cached_layout) };

        let big_layout = Layout::from_size_align(2 * 1024 * 1024, 16).unwrap();
        let big = unsafe { Yimalloc.alloc(big_layout) };
        assert!(!big.is_null());
        unsafe { core::ptr::write_bytes(big, 0x42, 4096) };
        let standalone_big = Layout::from_size_align(3 * 1024 * 1024, 16).unwrap();
        let sb = unsafe { Yimalloc.alloc(standalone_big) };
        assert!(!sb.is_null());
        unsafe { core::ptr::write_bytes(sb, 0x5A, 4096) };
        let cached_2m_layout = Layout::from_size_align(2 * 1024 * 1024, 16).unwrap();
        // SAFETY: `sb` came from Yimalloc::alloc; shrinking 3 MiB -> 2 MiB stays
        // in place even when TLS cache or bins hold 2 MiB blocks (except under
        // hardening or system-backing where standalone blocks relocate).
        let shrunk = unsafe { Yimalloc.realloc(sb, standalone_big, cached_2m_layout.size()) };
        assert!(!shrunk.is_null());
        assert_eq!(
            unsafe { core::slice::from_raw_parts(shrunk, 4096) },
            &[0x5A; 4096]
        );
        if os::uses_direct_vm() && !cfg!(feature = "hardening") {
            assert_eq!(shrunk, sb, "standalone shrink must stay in place");
        }
        unsafe {
            Yimalloc.dealloc(shrunk, cached_2m_layout);
            Yimalloc.dealloc(big, big_layout);
        }
    }
}
