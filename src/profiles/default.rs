//! `default` submodule.
#[allow(unused_imports)]
use super::*;

// The default `Yimalloc` profile keeps exact 0.2.1 behavior and precedence.
impl AllocPolicy for crate::Yimalloc {
    const USE_EXPERIMENTS: bool = true;
    const LARGE_SLOTS: usize = YIMALLOC_SPEC.large_slots;
    const TCACHE_BIN_BUDGET: usize = YIMALLOC_SPEC.tcache_bin_budget;
    const TCACHE_LARGE_BUDGET: usize = YIMALLOC_SPEC.tcache_large_budget;
    const CAP_BYTES_PER_CLASS: usize = YIMALLOC_SPEC.cap_bytes_per_class;
    const MAX_WARM_SMALL_SLICES: usize = YIMALLOC_SPEC.max_warm_small_slices;
    const MAX_WARM_LARGE_GRANULES: usize = YIMALLOC_SPEC.max_warm_large_granules;
    const LARGE_BIN_MAX_BYTES: usize = YIMALLOC_SPEC.large_bin_max_bytes;
    const LARGE_BIN_PER_BIN_BYTES: usize = YIMALLOC_SPEC.large_bin_per_bin_bytes;
    const HUGE_CACHE_MAX_BYTES: usize = YIMALLOC_SPEC.huge_cache_max_bytes;
    const HUGE_DECAY_NS: u64 = YIMALLOC_SPEC.huge_decay_ns;
    const CAPS: [u32; SMALL_CLASSES] = crate::class::build_caps_with(Self::CAP_BYTES_PER_CLASS);
    const MAX_CHAINS: [usize; SMALL_CLASSES] =
        crate::class::build_max_chains_with(Self::CAP_BYTES_PER_CLASS);
    fn policy_params() -> &'static crate::classical::PolicyParams {
        &crate::classical::yimalloc_tc::PARAMS
    }
}
