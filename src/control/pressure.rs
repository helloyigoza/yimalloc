//! Adaptive budget- and RSS-driven memory controller (`#![forbid(unsafe_code)]`).
//!
//! Lets async runtimes (for example Tokio `on_thread_park`) and periodic
//! governors stay zero-syscall on normal paths while reclaiming excess memory
//! smoothly once per-thread retention or process RSS crosses typed thresholds.

use super::{AllocatorController, PurgeReport, ThreadTrimReport, TrimPolicy, YimallocController};

/// Thresholds controlling adaptive per-thread and process-wide reclamation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// Per-thread soft retention limit (`tcache + PooledBuf`). Above this,
    /// [`AdaptiveController::maybe_trim_current_thread`] trims back down.
    pub thread_soft_bytes: usize,
    /// Target allocator cache ceiling applied during soft/elevated trims.
    pub thread_trim_target_bytes: usize,
    /// Optional process RSS soft threshold (`Elevated` pressure).
    pub process_soft_rss_bytes: Option<usize>,
    /// Optional process RSS hard threshold (`Critical` pressure).
    pub process_hard_rss_bytes: Option<usize>,
}

impl BudgetPolicy {
    /// Low-latency server preset (e.g. orderflow/compute engines): keeps up to
    /// 1 MiB hot per thread before trimming back to 512 KiB.
    pub const LOW_LATENCY_SERVER: Self = Self {
        thread_soft_bytes: 1024 * 1024,
        thread_trim_target_bytes: 512 * 1024,
        process_soft_rss_bytes: None,
        process_hard_rss_bytes: None,
    };

    /// Balanced service preset (e.g. web/API/bot runtimes): keeps up to 768 KiB
    /// per thread before trimming back to 256 KiB.
    pub const BALANCED_SERVICE: Self = Self {
        thread_soft_bytes: 768 * 1024,
        thread_trim_target_bytes: 256 * 1024,
        process_soft_rss_bytes: None,
        process_hard_rss_bytes: None,
    };

    /// Tight memory preset for constrained containers.
    pub const LOW_MEMORY: Self = Self {
        thread_soft_bytes: 256 * 1024,
        thread_trim_target_bytes: 64 * 1024,
        process_soft_rss_bytes: None,
        process_hard_rss_bytes: None,
    };

    /// Attach optional process-wide RSS soft and hard watermarks.
    #[inline]
    pub const fn with_process_rss_limits(
        self,
        soft_bytes: Option<usize>,
        hard_bytes: Option<usize>,
    ) -> Self {
        Self {
            process_soft_rss_bytes: soft_bytes,
            process_hard_rss_bytes: hard_bytes,
            ..self
        }
    }
}

/// Memory-pressure tier evaluated by [`AdaptiveController`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressureLevel {
    /// Within configured per-thread and process budgets.
    #[default]
    Normal,
    /// Per-thread soft budget or process soft RSS watermark exceeded.
    Elevated,
    /// Process hard RSS watermark exceeded.
    Critical,
}

/// Result of [`AdaptiveController::reclaim_if_pressured`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReclaimOutcome {
    /// Evaluated pressure level before reclamation ran.
    pub pressure: PressureLevel,
    /// Bytes released from the calling thread (zero under [`PressureLevel::Normal`]).
    pub thread_trim: ThreadTrimReport,
    /// Global pool bytes released (non-zero only under [`PressureLevel::Critical`]).
    pub global_purge: PurgeReport,
}

/// Budget-driven wrapper over any [`AllocatorController`].
#[derive(Clone, Copy, Debug)]
pub struct AdaptiveController<C: AllocatorController = YimallocController> {
    controller: C,
    policy: BudgetPolicy,
}

impl AdaptiveController<YimallocController> {
    /// Construct a controller backed by [`YimallocController`].
    #[inline]
    pub const fn with_policy(policy: BudgetPolicy) -> Self {
        Self::new(YimallocController, policy)
    }
}

impl<C: AllocatorController> AdaptiveController<C> {
    /// Wrap `controller` with `policy`.
    #[inline]
    pub const fn new(controller: C, policy: BudgetPolicy) -> Self {
        Self { controller, policy }
    }

    /// Evaluate pressure using current thread budget and optional process RSS.
    #[inline]
    pub fn pressure_level(&self) -> PressureLevel {
        self.evaluate_with_rss(crate::current_rss_bytes())
    }

    /// Pure evaluator accepting an explicit RSS reading (useful for tests and
    /// callers that already sampled RSS in a governor loop).
    #[inline]
    pub fn evaluate_with_rss(&self, rss_bytes: Option<usize>) -> PressureLevel {
        if let (Some(hard), Some(rss)) = (self.policy.process_hard_rss_bytes, rss_bytes) {
            if rss >= hard {
                return PressureLevel::Critical;
            }
        }
        if let (Some(soft), Some(rss)) = (self.policy.process_soft_rss_bytes, rss_bytes) {
            if rss >= soft {
                return PressureLevel::Elevated;
            }
        }
        if self.controller.thread_budget().total_bytes() > self.policy.thread_soft_bytes {
            return PressureLevel::Elevated;
        }
        PressureLevel::Normal
    }

    /// Zero-syscall fast path for runtime `on_thread_park` hooks: trims only
    /// when the calling thread actually exceeded [`BudgetPolicy::thread_soft_bytes`].
    #[inline]
    pub fn maybe_trim_current_thread(&self) -> ThreadTrimReport {
        if self.controller.thread_budget().total_bytes() <= self.policy.thread_soft_bytes {
            return ThreadTrimReport::default();
        }
        self.controller
            .trim_current_thread(TrimPolicy::PreserveBuffers {
                max_allocator_bytes: self.policy.thread_trim_target_bytes,
            })
    }

    /// Escalating reclaim driven by current thread budget and optional RSS reading.
    #[inline]
    pub fn reclaim_if_pressured(&self) -> ReclaimOutcome {
        self.reclaim_with_rss(crate::current_rss_bytes())
    }

    /// Escalating reclaim using a caller-supplied RSS sample.
    #[inline]
    pub fn reclaim_with_rss(&self, rss_bytes: Option<usize>) -> ReclaimOutcome {
        let pressure = self.evaluate_with_rss(rss_bytes);
        match pressure {
            PressureLevel::Normal => ReclaimOutcome::default(),
            PressureLevel::Elevated => ReclaimOutcome {
                pressure,
                thread_trim: self.controller.trim_current_thread(TrimPolicy::KeepBytes(
                    self.policy.thread_trim_target_bytes,
                )),
                global_purge: PurgeReport::default(),
            },
            PressureLevel::Critical => ReclaimOutcome {
                pressure,
                thread_trim: self.controller.trim_current_thread(TrimPolicy::Aggressive),
                global_purge: self.controller.purge_global(),
            },
        }
    }
}
