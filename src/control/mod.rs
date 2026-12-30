//! Modular manual allocator controllers (`#![forbid(unsafe_code)]`).
//!
//! Gives applications explicit, typed, zero-overhead control over global pool
//! purging, per-thread cache trimming, `PooledBuf` scratch retention, and
//! scoped RAII trimming on heavy blocking tasks — without leaking raw byte
//! magic numbers or duplicating `clear_buffer_pool()` boilerplate across crates.
//!
//! Typical usage:
//! ```
//! use yimalloc::control::{AllocatorController, ScopedThreadTrim, TrimPolicy, YimallocController};
//!
//! let ctrl = YimallocController;
//! let _guard = ScopedThreadTrim::blocking_task();
//! let budget = ctrl.thread_budget();
//! let _ = budget.total_bytes();
//! ```

#![forbid(unsafe_code)]

use crate::buffer::{buffer_pool_stats, clear_buffer_pool_bytes};
use crate::{cached_bytes_current_thread, purge_current_thread, trim_current_thread};

/// Structured byte counts returned by a global purge cycle.
///
/// Stage 2 (`large_bin_bytes`) hands blocks back into the segment pools that
/// stage 3 (`warm_pool_bytes`) then advises/unmaps, so [`Self::total_upper_bound`]
/// may count those spans twice (matching legacy [`crate::purge()`] semantics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PurgeReport {
    /// Bytes unmapped by draining central lists and transfer rings.
    pub central_bytes: usize,
    /// Bytes drained from global large-bin buckets into segment pools.
    pub large_bin_bytes: usize,
    /// Bytes released/advised from huge cache and warm OS pools.
    pub warm_pool_bytes: usize,
    /// Bytes unmapped from `c-abi` metadata map shards (`0` without `c-abi`).
    pub cabi_map_bytes: usize,
}

impl PurgeReport {
    /// Upper-bound sum across all purge stages (matches [`crate::purge()`]).
    #[inline]
    pub const fn total_upper_bound(self) -> usize {
        self.central_bytes
            .saturating_add(self.large_bin_bytes)
            .saturating_add(self.warm_pool_bytes)
            .saturating_add(self.cabi_map_bytes)
    }
}

/// Structured byte counts released from the calling thread's caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadTrimReport {
    /// Total capacity dropped from the calling thread's `PooledBuf` pool.
    pub buffer_pool_bytes: usize,
    /// Bytes released from the calling thread's allocator bins/spares/large slots.
    pub allocator_bytes: usize,
}

impl ThreadTrimReport {
    /// Total bytes released across both the scratch buffer pool and tcache.
    #[inline]
    pub const fn total(self) -> usize {
        self.buffer_pool_bytes.saturating_add(self.allocator_bytes)
    }
}

/// Snapshot of the calling thread's retained allocator and scratch-pool bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadBudget {
    /// Bytes currently retained in this thread's classical bins/spares/large slots.
    pub cached_allocator_bytes: usize,
    /// Number of scratch buffers currently parked in this thread's `PooledBuf` pool.
    pub pooled_buf_count: usize,
    /// Total capacity of parked `PooledBuf` buffers in bytes.
    pub pooled_buf_bytes: usize,
}

impl ThreadBudget {
    /// Combined bytes retained by this thread's allocator cache and scratch pool.
    #[inline]
    pub const fn total_bytes(self) -> usize {
        self.cached_allocator_bytes
            .saturating_add(self.pooled_buf_bytes)
    }
}

/// Typed policy for manual per-thread trimming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimPolicy {
    /// Drain the `PooledBuf` scratch pool and every byte of this thread's tcache.
    Aggressive,
    /// Drain the `PooledBuf` scratch pool and trim this thread's tcache to `max_bytes`.
    KeepBytes(usize),
    /// Keep parked `PooledBuf` buffers warm; trim only the allocator tcache.
    PreserveBuffers {
        /// Target upper bound for retained allocator tcache bytes.
        max_allocator_bytes: usize,
    },
}

impl TrimPolicy {
    /// Recommended preset after heavy blocking I/O or compaction tasks (keeps
    /// up to 256 KiB of hot small-class cache while dropping scratch buffers).
    pub const BLOCKING_TASK: Self = Self::KeepBytes(256 * 1024);
    /// Recommended preset when a runtime worker thread stops.
    pub const WORKER_STOP: Self = Self::Aggressive;
    /// Conservative preset for parking workers that are expected to wake soon.
    pub const PARKING: Self = Self::PreserveBuffers {
        max_allocator_bytes: 512 * 1024,
    };
}

/// Pluggable interface for manual allocator memory control.
///
/// Consumers can program against this trait to stay decoupled from backend
/// selection (for example switching between [`YimallocController`] and
/// [`NoopController`] under an A/B allocator feature flag).
pub trait AllocatorController {
    /// Release cached global memory back to the OS.
    fn purge_global(&self) -> PurgeReport;

    /// Trim the calling thread's caches according to `policy`.
    fn trim_current_thread(&self, policy: TrimPolicy) -> ThreadTrimReport;

    /// Inspect retained bytes on the calling thread (panic-free, allocation-free).
    fn thread_budget(&self) -> ThreadBudget;
}

/// Default zero-sized controller bound to the active `yimalloc` runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct YimallocController;

impl AllocatorController for YimallocController {
    #[inline]
    fn purge_global(&self) -> PurgeReport {
        crate::purge_with_report()
    }

    #[inline]
    fn trim_current_thread(&self, policy: TrimPolicy) -> ThreadTrimReport {
        match policy {
            TrimPolicy::Aggressive => ThreadTrimReport {
                buffer_pool_bytes: clear_buffer_pool_bytes(),
                allocator_bytes: purge_current_thread(),
            },
            TrimPolicy::KeepBytes(max_bytes) => ThreadTrimReport {
                buffer_pool_bytes: clear_buffer_pool_bytes(),
                allocator_bytes: trim_current_thread(max_bytes),
            },
            TrimPolicy::PreserveBuffers {
                max_allocator_bytes,
            } => ThreadTrimReport {
                buffer_pool_bytes: 0,
                allocator_bytes: trim_current_thread(max_allocator_bytes),
            },
        }
    }

    #[inline]
    fn thread_budget(&self) -> ThreadBudget {
        let stats = buffer_pool_stats();
        ThreadBudget {
            cached_allocator_bytes: cached_bytes_current_thread(),
            pooled_buf_count: stats.retained,
            pooled_buf_bytes: stats.retained_bytes,
        }
    }
}

/// Zero-sized no-op controller for fallback allocators or unit tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopController;

impl AllocatorController for NoopController {
    #[inline]
    fn purge_global(&self) -> PurgeReport {
        PurgeReport::default()
    }

    #[inline]
    fn trim_current_thread(&self, _policy: TrimPolicy) -> ThreadTrimReport {
        ThreadTrimReport::default()
    }

    #[inline]
    fn thread_budget(&self) -> ThreadBudget {
        ThreadBudget::default()
    }
}

/// RAII scope guard that trims the calling thread when dropped (including on
/// early `?` returns or stack unwinding).
pub struct ScopedThreadTrim<C: AllocatorController = YimallocController> {
    controller: C,
    policy: TrimPolicy,
    armed: bool,
}

impl ScopedThreadTrim<YimallocController> {
    /// Trim using [`TrimPolicy::BLOCKING_TASK`] when this scope exits.
    #[inline]
    pub const fn blocking_task() -> Self {
        Self::new(YimallocController, TrimPolicy::BLOCKING_TASK)
    }

    /// Trim using [`TrimPolicy::WORKER_STOP`] when this scope exits.
    #[inline]
    pub const fn worker_stop() -> Self {
        Self::new(YimallocController, TrimPolicy::WORKER_STOP)
    }
}

impl<C: AllocatorController> ScopedThreadTrim<C> {
    /// Create a scope guard backed by `controller` and `policy`.
    #[inline]
    pub const fn new(controller: C, policy: TrimPolicy) -> Self {
        Self {
            controller,
            policy,
            armed: true,
        }
    }

    /// Cancel the pending trim on drop (for example if the task ended up trivial).
    #[inline]
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Trim immediately, disarm the guard, and return the released-byte report.
    #[inline]
    pub fn finish(mut self) -> ThreadTrimReport {
        self.armed = false;
        self.controller.trim_current_thread(self.policy)
    }
}

impl<C: AllocatorController> Drop for ScopedThreadTrim<C> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.controller.trim_current_thread(self.policy);
        }
    }
}

mod pressure;
pub use pressure::{AdaptiveController, BudgetPolicy, PressureLevel, ReclaimOutcome};

#[cfg(test)]
mod tests;
