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
pub mod experimental;
pub(crate) mod os;
pub mod profile;
pub mod profiles;
pub mod stats;
pub(crate) mod sync;

#[cfg(feature = "allocator-api")]
mod allocator_api;

pub use buffer::{
    buffer_pool_stats, clear_buffer_pool, LocalBufPool, LocalPooledBuf, PoolStats, PooledBuf,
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
pub fn purge() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_call();
    // Highest-level caches first: pages they release fall back into the `os`
    // warm pools, which the final stage advises/unmaps in this same call. The
    // reverse order would leave those pages resident until the next `purge()`.
    let mut freed = crate::classical::purge_central_active();
    // Stage 2 drains the global large-bin cache; stage 3 then advises the
    // granules it just returned to the warm pool, in this same call.
    freed += active_purge_large_bins();
    freed += crate::os::purge_warm_pools();
    #[cfg(feature = "c-abi")]
    {
        freed += crate::cabi::purge_shards();
    }
    #[cfg(feature = "profile")]
    crate::profile::note_purge_bytes(freed);
    freed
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

#[cfg(all(target_os = "linux", not(miri)))]
mod fork_support {
    use core::cell::Cell;
    use core::ffi::c_int;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::thread_local;

    const UNINSTALLED: u64 = 0;
    /// Some thread is inside `pthread_atfork` right now. Waiting threads yield
    /// boundedly and recover orphaned child states; see `install`.
    const INSTALLING: u64 = 1;
    const INSTALLED: u64 = 2;
    const STATE_MASK: u64 = 0b11;
    const PID_SHIFT: u32 = 2;

    /// Bounded spin + yield budget before backing off uncached to avoid AB-BA
    /// deadlocks against glibc's internal atfork / dynamic-linker locks.
    const SPIN_LIMIT: u32 = 64;
    const YIELD_LIMIT: u32 = 256;

    /// Installation state and installer PID packed into one word:
    /// `state | (pid << PID_SHIFT)`. A single CAS publishes both atomically,
    /// closing the window where a fork child could observe `INSTALLING` with
    /// PID 0 and fail to recover.
    static STATE_WORD: AtomicU64 = AtomicU64::new(UNINSTALLED);

    #[inline]
    const fn pack(state: u64, pid: u32) -> u64 {
        state | ((pid as u64) << PID_SHIFT)
    }

    #[inline]
    const fn state_of(word: u64) -> u64 {
        word & STATE_MASK
    }

    #[inline]
    const fn pid_of(word: u64) -> u32 {
        (word >> PID_SHIFT) as u32
    }

    // True only on the thread currently inside `pthread_atfork`. `pthread_atfork`
    // is allowed to allocate internally; such a re-entrant `malloc` must return
    // immediately (uncached) instead of waiting for its own registration or
    // starting a second one.
    thread_local! {
        static IN_INSTALL: Cell<bool> = const { Cell::new(false) };
    }

    /// True when this thread is inside `pthread_atfork`. `try_with` keeps this
    /// panic-free if the TLS is already destroyed during thread teardown.
    #[inline]
    fn in_install() -> bool {
        IN_INSTALL.try_with(|f| f.get()).unwrap_or(false)
    }

    /// Enter the installer role on this thread, returning `None` when this
    /// thread is already inside `pthread_atfork` (a re-entrant `malloc`) or the
    /// TLS is gone during thread teardown. Both cases must return without
    /// waiting or registering: waiting would self-deadlock on the re-entrant
    /// call and registration is meaningless while a thread is tearing down.
    fn enter_install() -> Option<InstallGuard> {
        match IN_INSTALL.try_with(|f| {
            if f.get() {
                false
            } else {
                f.set(true);
                true
            }
        }) {
            Ok(true) => Some(InstallGuard),
            _ => None,
        }
    }

    /// Clears `IN_INSTALL` on drop, so the flag is reset even if
    /// `pthread_atfork` panics through FFI.
    struct InstallGuard;

    impl Drop for InstallGuard {
        fn drop(&mut self) {
            let _ = IN_INSTALL.try_with(|f| f.set(false));
        }
    }

    extern "C" {
        fn pthread_atfork(
            prepare: Option<unsafe extern "C" fn()>,
            parent: Option<unsafe extern "C" fn()>,
            child: Option<unsafe extern "C" fn()>,
        ) -> c_int;
    }

    unsafe extern "C" fn prepare() {
        // SAFETY: runs in the forking thread. Every lock is acquired in the
        // same global order used at runtime (map -> central -> page pools), so
        // no cycle exists and the child receives an unlocked allocator.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_prepare();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::classical::atfork_prepare();
                crate::os::atfork_prepare();
            }
        }
    }

    unsafe extern "C" fn parent() {
        // SAFETY: balanced reverse-order release after `prepare`.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_parent();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::os::atfork_parent();
                crate::classical::atfork_parent();
            }
        }
    }

    unsafe extern "C" fn child() {
        // SAFETY: resets lock words in the single-threaded fork child.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_child();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::os::atfork_child();
                crate::classical::atfork_child();
            }
        }
        // The child must not inherit the parent's committed profile totals or
        // the forking thread's local counters. The parent process is unaffected
        // (copy-on-write). Non-Linux has no atfork handlers, so no call there.
        #[cfg(feature = "profile")]
        crate::profile::fork_reset_child();
    }

    pub(super) fn install() -> bool {
        // The installer holds NO allocator locks while calling
        // `pthread_atfork`: `maybe_install` runs before the first lock in
        // `big_alloc`, `big_alloc_zeroed` and `try_arm`, the `.init_array` entry
        // runs before `main` and any allocation, and preload's `ensure_atfork`
        // runs before allocation as well.
        if in_install() {
            // Re-entrant `malloc` from inside `pthread_atfork` on the installing
            // thread. Never block or register again: run uncached and let the
            // outer call finish.
            return false;
        }
        let my_pid = std::process::id();
        let mut spins = 0u32;
        let mut yields = 0u32;
        loop {
            let word = STATE_WORD.load(Ordering::Acquire);
            let state = state_of(word);
            if state == INSTALLED {
                return true;
            }
            if state == INSTALLING {
                // Another thread (or a pre-fork parent thread whose child
                // inherited stale `INSTALLING`) owns registration. The owner
                // PID is published atomically with the state transition.
                let owner = pid_of(word);
                if owner != 0 && owner != my_pid {
                    // A fork child cannot resume the parent's installer
                    // thread; reset `INSTALLING` and re-register safely.
                    let _ = STATE_WORD.compare_exchange(
                        word,
                        UNINSTALLED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    continue;
                }
                if spins < SPIN_LIMIT {
                    spins += 1;
                    core::hint::spin_loop();
                } else if yields < YIELD_LIMIT {
                    yields += 1;
                    std::thread::yield_now();
                } else {
                    // Timed out waiting on `INSTALLING`: this thread may hold
                    // an internal libc lock (e.g. `atfork_lock` or loader lock)
                    // that `pthread_atfork` needs. Back off uncached (`DEAD`)
                    // instead of deadlocking.
                    return false;
                }
                continue;
            }
            if STATE_WORD
                .compare_exchange(
                    UNINSTALLED,
                    pack(INSTALLING, my_pid),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                // Registration window: mark this thread re-entrant so a `malloc`
                // performed inside `pthread_atfork` returns immediately instead
                // of waiting on its own `INSTALLING` state. The guard also
                // clears the flag if `pthread_atfork` unwinds.
                let _guard = match enter_install() {
                    Some(g) => g,
                    // TLS disappeared during thread teardown between the check
                    // and the CAS: undo and let the caller run uncached.
                    None => {
                        STATE_WORD.store(UNINSTALLED, Ordering::Release);
                        return false;
                    }
                };
                // SAFETY: first and only registration of these handlers in this
                // state. A failure is NOT latched: early process constructors can
                // run before libc's atfork list is ready on some loaders, and a
                // later allocator slow path should be able to retry.
                let rc = unsafe { pthread_atfork(Some(prepare), Some(parent), Some(child)) };
                // The guard lives until this block ends, i.e. after the state
                // store below: a re-entrant malloc must still see IN_INSTALL.
                if rc == 0 {
                    STATE_WORD.store(INSTALLED, Ordering::Release);
                    return true;
                }
                STATE_WORD.store(UNINSTALLED, Ordering::Release);
                return false;
            }
            // Lost the race to another installer; re-read the state and retry.
        }
    }

    /// Register on allocator slow paths as well as from the constructor: the
    /// `.init_array` entry can be dropped by the linker when this object file
    /// is not otherwise referenced, so lazy registration makes `fork()` safety
    /// independent of link-time reachability. One relaxed load on cold paths
    /// only — the fast path never observes it.
    ///
    /// `install()` is entered for both `UNINSTALLED` and `INSTALLING`: if
    /// another thread is mid-registration this thread must wait for the
    /// handlers to exist rather than proceed unregistered. The re-entrant
    /// `malloc` from the installer's own `pthread_atfork` is distinguished by
    /// the thread-local guard inside `install()` and returns immediately.
    #[inline]
    pub(crate) fn maybe_install() {
        if state_of(STATE_WORD.load(Ordering::Relaxed)) != INSTALLED {
            install();
        }
    }

    pub(super) fn installed() -> bool {
        state_of(STATE_WORD.load(Ordering::Acquire)) == INSTALLED
    }

    // Process constructor: register before `main`, so a `fork()` racing with
    // allocations in other threads cannot leave locks held in the child.
    #[used]
    #[link_section = ".init_array"]
    static INIT_ARRAY_ENTRY: unsafe extern "C" fn() = {
        unsafe extern "C" fn init() {
            install();
        }
        init
    };

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn packed_state_carries_pid_atomically() {
            let w = pack(INSTALLING, 0xC0FFEE);
            assert_eq!(state_of(w), INSTALLING);
            assert_eq!(pid_of(w), 0xC0FFEE);
            assert_eq!(state_of(pack(INSTALLED, 0)), INSTALLED);
            assert_eq!(state_of(pack(UNINSTALLED, 0)), UNINSTALLED);
            // State bits never bleed into the PID field and vice versa.
            assert_eq!(pid_of(pack(INSTALLED, 1234)), 1234);
        }
    }
}

#[cfg(not(all(target_os = "linux", not(miri))))]
mod fork_support {
    pub(super) fn install() -> bool {
        false
    }

    /// No-op: these platforms have no `pthread_atfork` registration to perform.
    #[inline(always)]
    pub(crate) fn maybe_install() {}

    pub(super) fn installed() -> bool {
        false
    }
}

use crate::classical::TcacheEngine;
use crate::profiles::AllocPolicy;
use core::alloc::{GlobalAlloc, Layout};

/// The allocator type. Downstream binaries declare their own
/// `#[global_allocator] static A: yimalloc::Yimalloc = yimalloc::Yimalloc;`;
/// the library never installs itself globally.
pub struct Yimalloc;

impl Yimalloc {
    pub const fn new() -> Self {
        Yimalloc
    }

    /// Compile-time metadata for the default 0.2.1 profile.
    pub const fn profile_spec() -> crate::profiles::ProfileSpec {
        crate::profiles::YIMALLOC_SPEC
    }
}

impl Default for Yimalloc {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // unused variants are documentation of the precedence order
pub(crate) enum Route {
    Classical,
    Big,
    #[cfg(feature = "x-freelist")]
    Freelist,
    #[cfg(feature = "x-slab")]
    Slab,
    #[cfg(feature = "x-arena")]
    Arena,
    #[cfg(feature = "x-bitmap")]
    Bitmap,
}

/// Requests above this size (or with rounded size > `BIG_MAX`) bypass size classes.
pub(crate) const BIG_MAX: usize = 16384;

pub(crate) const fn has_experiment() -> bool {
    !cfg!(feature = "hardening-light")
        && cfg!(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))
}

/// Feature-precedence route selection.
#[inline]
#[allow(dead_code)]
pub(crate) fn route(size: usize, align: usize) -> Route {
    if size == 0 {
        Route::Classical
    } else if size > BIG_MAX || align > 16 {
        if class::class_for_layout(size, align, BIG_MAX).is_some() {
            Route::Classical
        } else {
            Route::Big
        }
    } else if !has_experiment() {
        // `hardening` takes precedence over every experimental route even
        // though the x-* features may also be enabled (notably in
        // `--all-features` builds). Keep `route()` aligned with `raw_alloc`
        // and `raw_dealloc`.
        Route::Classical
    } else {
        #[cfg(feature = "x-freelist")]
        {
            Route::Freelist
        }
        // `x-transfer` is a deprecated no-op compatibility flag: it never
        // selects an experimental route and falls through to classical (or
        // other still-enabled x-* backends below).
        #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
        {
            Route::Slab
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            feature = "x-arena"
        ))]
        {
            Route::Arena
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            not(feature = "x-arena"),
            feature = "x-bitmap"
        ))]
        {
            Route::Bitmap
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            not(feature = "x-arena"),
            not(feature = "x-bitmap")
        ))]
        {
            Route::Classical
        }
    }
}

#[inline]
fn big_sys_layout(layout: Layout) -> Option<Layout> {
    let align = layout.align().max(16);
    let size = layout.size();
    let bucket_size = if size > BIG_MAX && size <= 1024 * 1024 && align <= 4096 {
        // Two sub-buckets per power of two in (16 KiB ..= 1 MiB]: 12 buckets
        // total, <= 33% internal slack, exact powers of two stay unchanged.
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 1);
        (size + step - 1) & !(step - 1)
    } else if size > 1024 * 1024 && size <= 8 * 1024 * 1024 && align <= 4096 {
        // Four sub-buckets per power of two in (1 MiB ..= 8 MiB]: 12 buckets
        // total (1.25M..8M), <= 25% internal slack, exact MiB boundaries unchanged.
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 2);
        (size + step - 1) & !(step - 1)
    } else {
        size
    };
    Layout::from_size_align(bucket_size, align).ok()
}

/// Usable capacity reported by the C-ABI `malloc_usable_size` for a non-small
/// allocation in the big path. Mirrors the bucketing in [`big_sys_layout`] and
/// the kernel-page rounding applied by the direct-VM standalone/huge allocator.
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) fn big_usable_size(size: usize, align: usize) -> usize {
    let size = size.max(1);
    let layout = match Layout::from_size_align(size, align.max(1)) {
        Ok(l) => l,
        Err(_) => return size,
    };
    let sys_size = match big_sys_layout(layout) {
        Some(l) => l.size(),
        None => return size,
    };
    if os::uses_direct_vm() {
        let page = os::page_size();
        match sys_size.checked_add(page - 1) {
            Some(v) => v & !(page - 1),
            None => sys_size,
        }
    } else {
        sys_size
    }
}

/// Big-object path: backed by `os` (`LargeSegmentPool` / `mmap` / `mremap`, or
/// `System` fallback) with a small thread-local reuse cache in `classical`.
#[inline(never)]
unsafe fn big_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    // Fork handlers must exist before this thread takes a page-pool lock, even
    // in a process that has only ever made large allocations.
    crate::fork_support::maybe_install();
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if let Some(p) = P::tcache_large_pop(sys_layout.size(), sys_layout.align()) {
        stats::note_alloc(layout.size());
        return p;
    }
    // SAFETY: non-empty size, power-of-two align; os backend handles alignment.
    let p = unsafe { os::big_alloc_for::<P>(sys_layout) };
    if !p.is_null() {
        stats::note_alloc(layout.size());
    }
    p
}

#[cold]
#[inline(never)]
unsafe fn big_alloc_zeroed_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    // Fork handlers must exist before this thread takes a page-pool lock, even
    // when the process has only ever made zeroed large allocations.
    crate::fork_support::maybe_install();
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if let Some(p) = P::tcache_large_pop(sys_layout.size(), sys_layout.align()) {
        // Cached blocks may contain stale data; zero only the requested bytes.
        // SAFETY: `p` has at least `sys_layout.size() >= layout.size()` bytes.
        unsafe { core::ptr::write_bytes(p, 0, layout.size()) };
        stats::note_alloc(layout.size());
        return p;
    }
    // SAFETY: non-empty size, power-of-two align; os::big_alloc_zeroed preserves
    // OS clean zero pages when un-dirtied.
    let p = unsafe { os::big_alloc_zeroed_for::<P>(sys_layout, layout.size()) };
    if !p.is_null() {
        stats::note_alloc(layout.size());
    }
    p
}

#[inline(never)]
unsafe fn big_dealloc_for<P: AllocPolicy + TcacheEngine>(ptr: *mut u8, layout: Layout) {
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return,
    };
    stats::note_dealloc(layout.size());
    if P::tcache_large_push(ptr, sys_layout.size(), sys_layout.align()) {
        return;
    }
    // SAFETY: `ptr` came from `os::big_alloc(sys_layout)`.
    unsafe { os::big_dealloc_for::<P>(ptr, sys_layout) };
}

/// Grow/shrink an allocation strictly in place (without moving `ptr`) when possible.
#[cfg(feature = "c-abi")]
pub(crate) unsafe fn try_realloc_in_place(
    ptr: *mut u8,
    old_layout: Layout,
    new_size: usize,
) -> Option<*mut u8> {
    unsafe { try_realloc_in_place_for::<crate::Yimalloc>(ptr, old_layout, new_size) }
}

#[cfg(feature = "c-abi")]
unsafe fn try_realloc_in_place_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    old_layout: Layout,
    new_size: usize,
) -> Option<*mut u8> {
    let old_norm = old_layout.size().max(1);
    let new_norm = new_size.max(1);
    let old_class = class::class_for_layout(old_norm, old_layout.align(), BIG_MAX);
    let new_class = class::class_for_layout(new_norm, old_layout.align(), BIG_MAX);
    if old_class.is_some() && old_class == new_class {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    if old_class.is_some() || new_class.is_some() {
        return None;
    }
    let old_valid = Layout::from_size_align(old_norm, old_layout.align()).ok()?;
    let old_sys = big_sys_layout(old_valid)?;
    let new_layout = Layout::from_size_align(new_norm, old_layout.align()).ok()?;
    let new_sys = big_sys_layout(new_layout)?;
    if old_sys == new_sys {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    if unsafe { os::try_big_realloc_in_place_for::<P>(ptr, old_sys, new_sys) } {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    None
}

/// Grow/shrink a big block in place via `os::big_realloc` (`LargeSegmentPool` or `mremap`).
unsafe fn big_realloc_system_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
) -> *mut u8 {
    let old_norm = layout.size().max(1);
    let old_layout = match Layout::from_size_align(old_norm, layout.align()) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    let old_sys = match big_sys_layout(old_layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    let new_layout = match Layout::from_size_align(new_size, layout.align()) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    let new_sys = match big_sys_layout(new_layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if old_sys == new_sys {
        stats::note_realloc(old_norm, new_size);
        return ptr;
    }
    if unsafe { os::try_big_realloc_in_place_for::<P>(ptr, old_sys, new_sys) } {
        stats::note_realloc(old_norm, new_size);
        return ptr;
    }
    let copy = layout.size().min(new_size);
    // Relocation: prefer a matching TLS-cached large block, reusing the old
    // block in the cache instead of returning it to the OS. Same
    // domain (`big_sys_layout` size/align) as `big_alloc`/`big_dealloc`; stats
    // are only touched by the single `note_realloc` below.
    if let Some(new_ptr) = P::tcache_large_pop(new_sys.size(), new_sys.align()) {
        // SAFETY: `new_ptr` has `new_sys.size() >= copy` bytes and is distinct
        // from `ptr` (it was cached, not live); `ptr` has `layout.size() >= copy`.
        unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy) };
        if !P::tcache_large_push(ptr, old_sys.size(), old_sys.align()) {
            // SAFETY: `ptr` came from `os::big_alloc(old_sys)`.
            unsafe { os::big_dealloc_for::<P>(ptr, old_sys) };
        }
        stats::note_realloc(old_norm, new_size);
        return new_ptr;
    }
    // SAFETY: `ptr` came from `os::big_alloc(old_sys)` and `new_sys` is valid.
    let p = unsafe { os::big_realloc_for::<P>(ptr, old_sys, new_sys, copy) };
    if !p.is_null() {
        stats::note_realloc(old_norm, new_size);
    }
    p
}

#[cfg(any(
    feature = "x-freelist",
    feature = "x-slab",
    feature = "x-arena",
    feature = "x-bitmap"
))]
#[cfg_attr(feature = "hardening", allow(dead_code))]
unsafe fn experiment_alloc(layout: Layout, idx: u8) -> *mut u8 {
    #[cfg(feature = "x-freelist")]
    {
        unsafe { experimental::freelist::alloc(layout, idx) }
    }
    #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
    {
        return unsafe { experimental::slab::alloc(layout, idx) };
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        feature = "x-arena"
    ))]
    {
        return unsafe { experimental::arena::alloc(layout, idx) };
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        feature = "x-bitmap"
    ))]
    {
        unsafe { experimental::bitmap::alloc(layout, idx) }
    }
}

#[cfg(any(
    feature = "x-freelist",
    feature = "x-slab",
    feature = "x-arena",
    feature = "x-bitmap"
))]
#[cfg_attr(feature = "hardening", allow(dead_code))]
unsafe fn experiment_dealloc(ptr: *mut u8, layout: Layout) {
    #[cfg(feature = "x-freelist")]
    {
        unsafe { experimental::freelist::dealloc(ptr, layout) };
    }
    #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
    {
        unsafe { experimental::slab::dealloc(ptr, layout) };
        return;
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        feature = "x-arena"
    ))]
    {
        unsafe { experimental::arena::dealloc(ptr, layout) };
        return;
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        feature = "x-bitmap"
    ))]
    {
        unsafe { experimental::bitmap::dealloc(ptr, layout) };
    }
}

/// Dispatcher used by both `GlobalAlloc` and the benchmark API.
///
/// # Safety
/// `layout` must be non-empty; the caller must pair each pointer with the same
/// layout at deallocation time.
#[inline(always)]
pub(crate) unsafe fn raw_alloc(layout: Layout) -> *mut u8 {
    unsafe { raw_alloc_for::<crate::Yimalloc>(layout) }
}

#[inline(always)]
pub(crate) unsafe fn raw_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let p = unsafe { raw_alloc_impl_for::<P>(layout) };
    #[cfg(feature = "profile")]
    {
        if p.is_null() {
            crate::profile::note_alloc_fail();
        } else {
            crate::profile::note_alloc(layout.size(), layout.align());
        }
    }
    p
}

#[inline(always)]
fn use_experiment_route<P: AllocPolicy>() -> bool {
    P::USE_EXPERIMENTS && has_experiment()
}

/// Unprofiled allocation dispatcher shared by profiled entry points and
/// internal paths (e.g. `GlobalAlloc::alloc_zeroed` and `realloc` under
/// experiments) that account at their outermost operation boundary.
///
/// # Safety
/// Same contract as [`raw_alloc`].
#[inline(always)]
unsafe fn raw_alloc_impl_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let size = layout.size();
    let align = layout.align();

    if !use_experiment_route::<P>() {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            // SAFETY: `c < SMALL_CLASSES` and its natural alignment covers `align`.
            return unsafe { P::tcache_alloc_small(size, c) };
        }
        // SAFETY: non-empty layout outside small classes.
        return unsafe { big_alloc_for::<P>(layout) };
    }

    if size <= BIG_MAX && align <= 16 {
        let idx = class::class_index(size) as u8;
        #[cfg(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))]
        {
            // SAFETY: align <= 16 and `idx` is this layout's class.
            let p = unsafe { experiment_alloc(layout, idx) };
            if !p.is_null() {
                return p;
            }
        }
        // SAFETY: `idx` is valid and `align <= 16 <= class_align(idx)`.
        return unsafe { P::tcache_alloc_small(size, usize::from(idx)) };
    }

    if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
        // SAFETY: over-aligned small request handled by classical.
        return unsafe { P::tcache_alloc_small(size, c) };
    }

    // SAFETY: non-empty big layout.
    unsafe { big_alloc_for::<P>(layout) }
}

/// # Safety
/// `ptr` must be a live result of `raw_alloc` with the same `layout`.
#[inline(always)]
pub(crate) unsafe fn raw_dealloc(ptr: *mut u8, layout: Layout) {
    unsafe { raw_dealloc_for::<crate::Yimalloc>(ptr, layout) }
}

/// # Safety
/// `ptr` must be a live result of `raw_alloc_for::<P>` with the same `layout`.
#[inline(always)]
pub(crate) unsafe fn raw_dealloc_for<P: AllocPolicy + TcacheEngine>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_dealloc(layout.size());
    unsafe { raw_dealloc_impl_for::<P>(ptr, layout) };
}

/// Unprofiled deallocation dispatcher shared by profiled entry points and
/// internal paths that account at their outermost operation boundary.
///
/// # Safety
/// Same contract as [`raw_dealloc`].
#[inline(always)]
unsafe fn raw_dealloc_impl_for<P: AllocPolicy + TcacheEngine>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    let size = layout.size();
    let align = layout.align();

    if !use_experiment_route::<P>() {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            // SAFETY: matches `raw_alloc` routing.
            unsafe { P::tcache_dealloc_small(ptr, size, c) };
            return;
        }
        // SAFETY: matches `raw_alloc` big path.
        unsafe { big_dealloc_for::<P>(ptr, layout) };
        return;
    }

    if size <= BIG_MAX && align <= 16 {
        #[cfg(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))]
        {
            // SAFETY: pointer came from the active experiment or classical fallback.
            unsafe { experiment_dealloc(ptr, layout) };
            return;
        }
    }

    if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
        // SAFETY: matches `raw_alloc` over-aligned classical path.
        unsafe { P::tcache_dealloc_small(ptr, size, c) };
        return;
    }

    // SAFETY: matches `raw_alloc` big path.
    unsafe { big_dealloc_for::<P>(ptr, layout) };
}

#[inline]
pub(crate) unsafe fn global_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_fail();
                return core::ptr::null_mut();
            }
        }
    } else {
        layout
    };
    // SAFETY: layout is non-empty; GlobalAlloc caller upholds pairing rules.
    unsafe { raw_alloc_for::<P>(layout) }
}

#[inline]
pub(crate) unsafe fn global_dealloc_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
) {
    if ptr.is_null() {
        return;
    }
    let layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => return,
        }
    } else {
        layout
    };
    // SAFETY: pointer came from this allocator with the same layout.
    unsafe { raw_dealloc_for::<P>(ptr, layout) };
}

#[inline]
pub(crate) unsafe fn global_alloc_zeroed_for<P: AllocPolicy + TcacheEngine>(
    layout: Layout,
) -> *mut u8 {
    let norm_layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_zeroed(1, layout.align(), false);
                return core::ptr::null_mut();
            }
        }
    } else {
        layout
    };
    let class = class::class_for_layout(norm_layout.size(), norm_layout.align(), BIG_MAX);
    let Some(c) = class else {
        // SAFETY: non-empty big layout routed directly to big zeroed path.
        let p = unsafe { big_alloc_zeroed_for::<P>(norm_layout) };
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), !p.is_null());
        return p;
    };
    let p = if !use_experiment_route::<P>() {
        // SAFETY: `c` is the class for this layout.
        unsafe { P::tcache_alloc_small(norm_layout.size(), c) }
    } else {
        // SAFETY: experiments may own the small route; use the unprofiled
        // dispatcher because `alloc_zeroed` accounts the operation once.
        unsafe { raw_alloc_impl_for::<P>(norm_layout) }
    };
    if p.is_null() {
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), false);
        return p;
    }
    // SAFETY: p has at least layout.size() writable bytes.
    unsafe { core::ptr::write_bytes(p, 0, layout.size()) };
    #[cfg(feature = "profile")]
    crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), true);
    p
}

#[inline]
pub(crate) unsafe fn global_realloc_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
) -> *mut u8 {
    if ptr.is_null() {
        let new_layout = match Layout::from_size_align(new_size.max(1), layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_fail();
                return core::ptr::null_mut();
            }
        };
        // SAFETY: null input; delegate to alloc with normalized size.
        let p = unsafe { global_alloc_for::<P>(new_layout) };
        #[cfg(feature = "profile")]
        if !p.is_null() {
            crate::profile::note_realloc_null_success();
        }
        return p;
    }
    let new_size = new_size.max(1);
    let old_norm = layout.size().max(1);

    let old_class = class::class_for_layout(old_norm, layout.align(), BIG_MAX);
    let new_class = class::class_for_layout(new_size, layout.align(), BIG_MAX);

    // Fast path: both requests resolve to the exact same size class.
    if old_class.is_some() && old_class == new_class {
        stats::note_realloc(old_norm, new_size);
        #[cfg(feature = "profile")]
        crate::profile::note_realloc_success(old_norm, new_size, layout.align());
        return ptr;
    }

    // Big -> big: resized through the `os` backend (`LargeSegmentPool`
    // in-place growth/shrink, or `mremap` for standalone mappings).
    if old_class.is_none() && new_class.is_none() {
        // SAFETY: both layouts route to the big path.
        let p = unsafe { big_realloc_system_for::<P>(ptr, layout, new_size) };
        #[cfg(feature = "profile")]
        if p.is_null() {
            crate::profile::note_realloc_fail();
        } else {
            crate::profile::note_realloc_success(old_norm, new_size, layout.align());
        }
        return p;
    }

    let new_layout = match Layout::from_size_align(new_size, layout.align()) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_realloc_fail();
            return core::ptr::null_mut();
        }
    };
    // Validate the normalized old layout before allocating anything so an
    // impossible invalid layout cannot leak a newly allocated block.
    let old_layout = match Layout::from_size_align(old_norm, layout.align()) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_realloc_fail();
            return core::ptr::null_mut();
        }
    };
    let new_ptr = if !use_experiment_route::<P>() {
        match new_class {
            // SAFETY: `c` is the class for the new layout.
            Some(c) => unsafe { P::tcache_alloc_small(new_size, c) },
            // SAFETY: non-small new layout uses the big path.
            None => unsafe { big_alloc_for::<P>(new_layout) },
        }
    } else {
        // SAFETY: experiments may own the small route; unprofiled because
        // `realloc` accounts the logical transition once at the end.
        unsafe { raw_alloc_impl_for::<P>(new_layout) }
    };
    if new_ptr.is_null() {
        #[cfg(feature = "profile")]
        crate::profile::note_realloc_fail();
        return core::ptr::null_mut();
    }
    let copy = layout.size().min(new_size);
    // SAFETY: both blocks have at least `copy` valid bytes and are distinct.
    unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy) };
    if !use_experiment_route::<P>() {
        match old_class {
            // SAFETY: pointer came from this allocator with the old class.
            Some(c) => unsafe { P::tcache_dealloc_small(ptr, old_norm, c) },
            // SAFETY: pointer came from the big path with the old layout.
            None => unsafe { big_dealloc_for::<P>(ptr, old_layout) },
        }
    } else {
        // SAFETY: pointer came from this allocator with the original layout.
        unsafe { raw_dealloc_impl_for::<P>(ptr, old_layout) };
    }
    #[cfg(feature = "profile")]
    crate::profile::note_realloc_success(old_norm, new_size, layout.align());
    new_ptr
}

unsafe impl GlobalAlloc for Yimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_alloc_for::<Yimalloc>(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_dealloc_for::<Yimalloc>(ptr, layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_alloc_zeroed_for::<Yimalloc>(layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_realloc_for::<Yimalloc>(ptr, layout, new_size) }
    }
}

/// Run `f` with the internal instance of the allocator.
///
/// The allocator is a stateless ZST with process-global internals, so there is
/// no per-instance state to enter or leave: this is a thin passthrough kept for
/// API compatibility and for call sites that want to express intent.
pub fn with_allocator<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Allocate for benchmarking without going through the process global allocator.
#[inline(always)]
pub fn benchmark_alloc(size: usize, align: usize) -> *mut u8 {
    let layout = match Layout::from_size_align(size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_alloc_fail();
            return core::ptr::null_mut();
        }
    };
    // SAFETY: layout is non-empty and valid; caller pairs with benchmark_dealloc.
    unsafe { raw_alloc(layout) }
}

/// Free a pointer returned by `benchmark_alloc`.
///
/// # Safety
/// `p` must be null or a live pointer returned by `benchmark_alloc(size, align)`
/// (or `benchmark_realloc`) that has not yet been freed.
#[inline(always)]
pub unsafe fn benchmark_dealloc(p: *mut u8, size: usize, align: usize) {
    if p.is_null() {
        return;
    }
    let layout = match Layout::from_size_align(size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => return,
    };
    // SAFETY: pointer came from raw_alloc with this layout.
    unsafe { raw_dealloc(p, layout) };
}

/// Reallocate a pointer returned by `benchmark_alloc` (mirrors `GlobalAlloc::realloc`).
///
/// # Safety
/// `p` must be null or a live pointer returned by `benchmark_alloc(old_size, align)`
/// (or `benchmark_realloc`) that has not yet been freed.
#[inline(always)]
pub unsafe fn benchmark_realloc(
    p: *mut u8,
    old_size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    let layout = match Layout::from_size_align(old_size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    // SAFETY: layout is valid; caller pairs with benchmark_alloc/benchmark_dealloc.
    unsafe { Yimalloc.realloc(p, layout, new_size) }
}

#[cfg(test)]
mod tests {
    use super::*;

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
