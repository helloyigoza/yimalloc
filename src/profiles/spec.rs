//! `spec` submodule.
#[allow(unused_imports)]
use super::*;

/// Safe, `Copy` metadata describing every tunable knob of a profile.
///
/// This is truthful compile-time metadata, not a runtime configuration handle:
/// changing allocator behavior requires choosing a different profile type at
/// compile time (or rebuilding with changed constants).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileSpec {
    /// Stable identifier used in diagnostics and documentation.
    pub name: &'static str,
    /// Length of the per-thread `Tcache::large` slot array.
    pub large_slots: usize,
    /// Per-thread small-block cache byte budget (`TCACHE_BIN_BUDGET`).
    pub tcache_bin_budget: usize,
    /// Per-thread large-block cache byte budget (`TCACHE_LARGE_BUDGET`).
    pub tcache_large_budget: usize,
    /// Per-class thread-cache block cap input (`CAP_BYTES_PER_CLASS`).
    pub cap_bytes_per_class: usize,
    /// Warm dirty 64 KiB small-slice cap (`MAX_WARM_SMALL_SLICES`).
    pub max_warm_small_slices: usize,
    /// Warm dirty 4 KiB large-pool granule cap (`MAX_WARM_LARGE_GRANULES`).
    pub max_warm_large_granules: usize,
    /// Total `LARGE_BINS_ARR` cache cap (`LARGE_BIN_MAX_BYTES`).
    pub large_bin_max_bytes: usize,
    /// Per-bin `LARGE_BINS_ARR` cache cap (`LARGE_BIN_PER_BIN_BYTES`).
    pub large_bin_per_bin_bytes: usize,
    /// Process-wide `HugeCache` byte cap (`HUGE_CACHE_MAX_BYTES`).
    pub huge_cache_max_bytes: usize,
    /// Lazy `HugeCache` extent decay window in nanoseconds (`HUGE_DECAY_NS`).
    pub huge_decay_ns: u64,
}

/// Default `Yimalloc` profile: exact 0.2.1 constants.
pub const YIMALLOC_SPEC: ProfileSpec = ProfileSpec {
    name: "yimalloc-default",
    large_slots: 8,
    tcache_bin_budget: 256 * 1024,
    tcache_large_budget: 1024 * 1024,
    cap_bytes_per_class: 10 * 1024,
    max_warm_small_slices: 64,
    max_warm_large_granules: 6144,
    large_bin_max_bytes: 48 * 1024 * 1024,
    large_bin_per_bin_bytes: 8 * 1024 * 1024,
    huge_cache_max_bytes: 56 * 1024 * 1024,
    huge_decay_ns: 200_000_000,
};

/// Internal compile-time policy constants shared by the monomorphized
/// classical/os backends. `pub(crate)` on purpose: not public API surface.
#[allow(dead_code)] // some knobs are only consumed by the direct-VM os backend
pub(crate) trait AllocPolicy: 'static {
    /// Whether `x-*` experimental dispatchers may own the small route. The
    /// default `Yimalloc` keeps upstream precedence; app profiles stay on the
    /// parameterized classical engine so profile knobs always apply.
    const USE_EXPERIMENTS: bool;
    const LARGE_SLOTS: usize;
    const TCACHE_BIN_BUDGET: usize;
    const TCACHE_LARGE_BUDGET: usize;
    const CAP_BYTES_PER_CLASS: usize;
    const MAX_WARM_SMALL_SLICES: usize;
    const MAX_WARM_LARGE_GRANULES: usize;
    const LARGE_BIN_MAX_BYTES: usize;
    const LARGE_BIN_PER_BIN_BYTES: usize;
    const HUGE_CACHE_MAX_BYTES: usize;
    const HUGE_DECAY_NS: u64;
    const CAPS: [u32; SMALL_CLASSES];
    const MAX_CHAINS: [usize; SMALL_CLASSES];
    fn policy_params() -> &'static crate::classical::PolicyParams;
}
