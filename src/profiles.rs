//! Compile-time application-specific allocator profiles.
//!
//! Each profile is a distinct unit allocator type with its own `GlobalAlloc`
//! implementation, its own per-thread cache instance, and its own compile-time
//! slow-path/OS-pool parameters. Consumers select one profile at compile time
//! without writing any `unsafe` code (safe under `#![forbid(unsafe_code)]`):
//!
//! ```
//! # use std::alloc::GlobalAlloc;
//! # #[global_allocator]
//! # static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;
//! let v = vec![0u8; 64];
//! assert_eq!(v.len(), 64);
//! ```
//!
//! Profiles are **not** runtime-switchable. All profile allocator types share
//! one `Tcache` layout, the process-global central/transfer rings, and OS pools,
//! while each profile keeps its own tiny per-thread `Tcache` cell and compile-time
//! `PolicyParams`. Multiple profiles may safely be used in one process: cold
//! cache arming registers a profile's hooks in a bounded slot table, and
//! `yimalloc::purge()`, `yimalloc::purge_current_thread()`,
//! `yimalloc::trim_current_thread(...)`, the Linux `pthread_atfork` handlers,
//! and `profile` feature accounting route through those registered hooks (or
//! default to `Yimalloc` before any profile cache is armed).
//!
//! # Knob table
//!
//! | knob | `Yimalloc` (0.2.1) | `EscapeAgent` | `FudChartsApp` | `FudChartsFootprint` |
//! |---|---|---|---|---|
//! | `LARGE_SLOTS` (active Tcache large slots) | 8 | 4 | 12 | 16 |
//! | `TCACHE_BIN_BUDGET` | 256 KiB | 128 KiB | 384 KiB | 512 KiB |
//! | `TCACHE_LARGE_BUDGET` | 1 MiB | 256 KiB | 1 MiB | 2 MiB |
//! | `CAP_BYTES_PER_CLASS` | 10 KiB | 8 KiB | 12 KiB | 12 KiB |
//! | `MAX_WARM_SMALL_SLICES` | 64 | 32 | 64 | 96 |
//! | `MAX_WARM_LARGE_GRANULES` | 6144 | 2048 | 6144 | 8192 |
//! | `LARGE_BIN_MAX_BYTES` | 48 MiB | 24 MiB | 48 MiB | 64 MiB |
//! | `LARGE_BIN_PER_BIN_BYTES` | 8 MiB | 4 MiB | 8 MiB | 12 MiB |
//! | `HUGE_CACHE_MAX_BYTES` | 56 MiB | 32 MiB | 48 MiB | 64 MiB |
//! | `HUGE_DECAY_NS` | 200 ms | 100 ms | 200 ms | 150 ms |
//!
//! Fixed across all profiles: `HUGE_CACHE_SLOTS = 48`, `HUGE_CACHE_MAX_SIZE =
//! 8 MiB`, `MAX_EMPTY_LARGE_SEGS = 8`, `TRANSFER_SHARDS = 4`, the 44 size
//! classes, and the 64 KiB small-page geometry.
//!
//! These app values are workload-derived **hypotheses** (based on the observed
//! escape-agent and fudcharts-rs allocation mixtures) pending longer real
//! traces and A/B measurements; they are intentionally centralized here and in
//! `ProfileSpec` so they are easy to tune. The default `Yimalloc` row is exact
//! 0.2.1 parity and must not drift.

use crate::class::SMALL_CLASSES;
use core::alloc::{GlobalAlloc, Layout};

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

/// Implement `AllocPolicy` + safe unit allocator type + `GlobalAlloc` from a
/// single ordered knob list, so `ProfileSpec`, trait constants, and the
/// per-profile `PolicyParams` cannot drift apart.
macro_rules! define_app_profile {
    (
        $(#[$meta:meta])*
        $ty:ident,
        $spec:ident,
        $name:literal,
        large_slots = $large_slots:expr,
        tcache_bin_budget = $bin_budget:expr,
        tcache_large_budget = $large_budget:expr,
        cap_bytes_per_class = $cap_bytes:expr,
        max_warm_small_slices = $warm_slices:expr,
        max_warm_large_granules = $warm_granules:expr,
        large_bin_max_bytes = $bin_max:expr,
        large_bin_per_bin_bytes = $bin_per_bin:expr,
        huge_cache_max_bytes = $huge_max:expr,
        huge_decay_ns = $decay:expr,
        tc_module = $tc_mod:ident
    ) => {
        /// Compile-time compatible metadata for this profile.
        pub const $spec: ProfileSpec = ProfileSpec {
            name: $name,
            large_slots: $large_slots,
            tcache_bin_budget: $bin_budget,
            tcache_large_budget: $large_budget,
            cap_bytes_per_class: $cap_bytes,
            max_warm_small_slices: $warm_slices,
            max_warm_large_granules: $warm_granules,
            large_bin_max_bytes: $bin_max,
            large_bin_per_bin_bytes: $bin_per_bin,
            huge_cache_max_bytes: $huge_max,
            huge_decay_ns: $decay,
        };

        $(#[$meta])*
        ///
        /// A zero-sized, unit-constructible `GlobalAlloc` type. Use it as
        /// `#[global_allocator] static G: yimalloc::profiles::`
        #[doc = stringify!($ty)]
        /// ` = yimalloc::profiles::`
        #[doc = stringify!($ty)]
        /// `;` in safe (`#![forbid(unsafe_code)]`) consumer code.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $ty;

        impl $ty {
            /// Profile metadata (compile-time constants).
            pub const SPEC: ProfileSpec = $spec;

            /// Construct the allocator unit value.
            pub const fn new() -> Self {
                Self
            }

            /// Profile metadata (same as [`Self::SPEC`]).
            pub const fn profile_spec() -> ProfileSpec {
                Self::SPEC
            }

            /// Bytes currently retained in this thread's profile cache
            /// (small bins + spares + large slots); 0 before first use / on
            /// threads whose cache is disarmed or drained on exit.
            pub fn cached_bytes_current_thread() -> usize {
                <Self as crate::classical::TcacheEngine>::tcache_cached_bytes_current_thread()
            }
        }

        impl crate::profiles::AllocPolicy for $ty {
            const USE_EXPERIMENTS: bool = false;
            const LARGE_SLOTS: usize = $large_slots;
            const TCACHE_BIN_BUDGET: usize = $bin_budget;
            const TCACHE_LARGE_BUDGET: usize = $large_budget;
            const CAP_BYTES_PER_CLASS: usize = $cap_bytes;
            const MAX_WARM_SMALL_SLICES: usize = $warm_slices;
            const MAX_WARM_LARGE_GRANULES: usize = $warm_granules;
            const LARGE_BIN_MAX_BYTES: usize = $bin_max;
            const LARGE_BIN_PER_BIN_BYTES: usize = $bin_per_bin;
            const HUGE_CACHE_MAX_BYTES: usize = $huge_max;
            const HUGE_DECAY_NS: u64 = $decay;
            const CAPS: [u32; SMALL_CLASSES] =
                crate::class::build_caps_with(Self::CAP_BYTES_PER_CLASS);
            const MAX_CHAINS: [usize; SMALL_CLASSES] =
                crate::class::build_max_chains_with(Self::CAP_BYTES_PER_CLASS);
            fn policy_params() -> &'static crate::classical::PolicyParams {
                &crate::classical::$tc_mod::PARAMS
            }
        }

        // SAFETY: delegates to the crate's internal allocator engine with this
        // profile's compile-time policy; all pointer/layout invariants are
        // upheld by the same dispatchers used by `Yimalloc`.
        unsafe impl GlobalAlloc for $ty {
            #[inline]
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                unsafe { crate::global_alloc_for::<Self>(layout) }
            }

            #[inline]
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                unsafe { crate::global_dealloc_for::<Self>(ptr, layout) }
            }

            #[inline]
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                unsafe { crate::global_alloc_zeroed_for::<Self>(layout) }
            }

            #[inline]
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                unsafe { crate::global_realloc_for::<Self>(ptr, layout, new_size) }
            }
        }
    };
}

define_app_profile! {
    /// Long-running many-thread, low-RSS server profile: tight per-thread
    /// caches and small warm pools for small JSON/SSE churn plus rare 5 MiB
    /// snapshots (<= 60 MiB idle budget hypothesis).
    EscapeAgent,
    ESCAPE_AGENT_SPEC,
    "escape-agent",
    large_slots = 4,
    tcache_bin_budget = 128 * 1024,
    tcache_large_budget = 256 * 1024,
    cap_bytes_per_class = 8 * 1024,
    max_warm_small_slices = 32,
    max_warm_large_granules = 2048,
    large_bin_max_bytes = 24 * 1024 * 1024,
    large_bin_per_bin_bytes = 4 * 1024 * 1024,
    huge_cache_max_bytes = 32 * 1024 * 1024,
    huge_decay_ns = 100_000_000,
    tc_module = escape_agent_tc
}

define_app_profile! {
    /// Balanced web/bot profile (tokio + blocking pool; JSON/HTTP payloads).
    FudChartsApp,
    FUD_CHARTS_APP_SPEC,
    "fudcharts-app",
    large_slots = 12,
    tcache_bin_budget = 384 * 1024,
    tcache_large_budget = 1024 * 1024,
    cap_bytes_per_class = 12 * 1024,
    max_warm_small_slices = 64,
    max_warm_large_granules = 6144,
    large_bin_max_bytes = 48 * 1024 * 1024,
    large_bin_per_bin_bytes = 8 * 1024 * 1024,
    huge_cache_max_bytes = 48 * 1024 * 1024,
    huge_decay_ns = 200_000_000,
    tc_module = fud_charts_app_tc
}

define_app_profile! {
    /// Market-data ingest / footprint-rust profile: larger caches and pools for
    /// cross-thread flush/WAL/Parquet bursts within a 3-4 GiB MemoryMax.
    FudChartsFootprint,
    FUD_CHARTS_FOOTPRINT_SPEC,
    "fudcharts-footprint",
    large_slots = 16,
    tcache_bin_budget = 512 * 1024,
    tcache_large_budget = 2 * 1024 * 1024,
    cap_bytes_per_class = 12 * 1024,
    max_warm_small_slices = 96,
    max_warm_large_granules = 8192,
    large_bin_max_bytes = 64 * 1024 * 1024,
    large_bin_per_bin_bytes = 12 * 1024 * 1024,
    huge_cache_max_bytes = 64 * 1024 * 1024,
    huge_decay_ns = 150_000_000,
    tc_module = fud_charts_footprint_tc
}

/// Semantic preset for low-RSS, many-thread services: exact type alias of
/// [`EscapeAgent`] (128 KiB bin budget, 4 large slots, 32 MiB huge-cache cap).
///
/// Being an alias, `<LowRss as core::alloc::GlobalAlloc>` is the exact same
/// implementation as `EscapeAgent` and shares its thread-local cache; its
/// [`EscapeAgent::profile_spec()`] `name` remains `"escape-agent"`. No extra
/// TLS statics or `GlobalAlloc` impls are introduced.
///
/// ```
/// #![forbid(unsafe_code)]
/// let p = yimalloc::profiles::LowRss::new();
/// assert_eq!(yimalloc::profiles::LowRss::profile_spec(), yimalloc::profiles::ESCAPE_AGENT_SPEC);
/// let _ = p;
/// ```
pub type LowRss = EscapeAgent;

/// Semantic preset for general-purpose mixed application workloads: exact
/// type alias of [`FudChartsApp`] ("Balanced web/bot profile"; 384 KiB bin
/// budget, 12 large slots, 48 MiB huge-cache cap).
///
/// `Balanced` is an alias of `FudChartsApp` (same `GlobalAlloc` impl and
/// thread-local cache; `profile_spec().name` is `"fudcharts-app"`).
///
/// ```
/// #![forbid(unsafe_code)]
/// let p = yimalloc::profiles::Balanced::new();
/// assert_eq!(yimalloc::profiles::Balanced::profile_spec(), yimalloc::profiles::FUD_CHARTS_APP_SPEC);
/// let _ = p;
/// ```
pub type Balanced = FudChartsApp;

/// Semantic preset for maximum-throughput burst workloads with large caches
/// and pools: exact type alias of [`FudChartsFootprint`] (512 KiB bin budget,
/// 16 large slots, 2 MiB large-block Tcache budget, 64 MiB huge-cache cap).
///
/// `HighThroughput` is an alias of `FudChartsFootprint` (same `GlobalAlloc`
/// impl and thread-local cache; `profile_spec().name` is `"fudcharts-footprint"`).
///
/// ```
/// #![forbid(unsafe_code)]
/// let p = yimalloc::profiles::HighThroughput::new();
/// assert_eq!(yimalloc::profiles::HighThroughput::profile_spec(), yimalloc::profiles::FUD_CHARTS_FOOTPRINT_SPEC);
/// let _ = p;
/// ```
pub type HighThroughput = FudChartsFootprint;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class;

    const YIMALLOC_021: ProfileSpec = ProfileSpec {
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

    #[test]
    fn default_profile_matches_0_2_1_constants() {
        assert_eq!(YIMALLOC_SPEC, YIMALLOC_021);
        assert_eq!(<crate::Yimalloc as AllocPolicy>::LARGE_SLOTS, 8);
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::TCACHE_BIN_BUDGET,
            256 * 1024
        );
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::TCACHE_LARGE_BUDGET,
            1024 * 1024
        );
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::CAP_BYTES_PER_CLASS,
            10 * 1024
        );
        assert_eq!(<crate::Yimalloc as AllocPolicy>::MAX_WARM_SMALL_SLICES, 64);
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::MAX_WARM_LARGE_GRANULES,
            6144
        );
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::LARGE_BIN_MAX_BYTES,
            48 * 1024 * 1024
        );
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES,
            8 * 1024 * 1024
        );
        assert_eq!(
            <crate::Yimalloc as AllocPolicy>::HUGE_CACHE_MAX_BYTES,
            56 * 1024 * 1024
        );
        assert_eq!(<crate::Yimalloc as AllocPolicy>::HUGE_DECAY_NS, 200_000_000);
    }

    #[test]
    fn app_profile_knob_table_is_distinct_and_matches_specs() {
        let specs = [
            ESCAPE_AGENT_SPEC,
            FUD_CHARTS_APP_SPEC,
            FUD_CHARTS_FOOTPRINT_SPEC,
        ];
        for (i, a) in specs.iter().enumerate() {
            assert_ne!(*a, YIMALLOC_021, "{} equals default", a.name);
            for b in specs.iter().skip(i + 1) {
                assert_ne!(*a, *b, "{} and {} are identical", a.name, b.name);
            }
        }
        assert_eq!(EscapeAgent::SPEC, ESCAPE_AGENT_SPEC);
        assert_eq!(FudChartsApp::SPEC, FUD_CHARTS_APP_SPEC);
        assert_eq!(FudChartsFootprint::SPEC, FUD_CHARTS_FOOTPRINT_SPEC);

        assert_eq!(ESCAPE_AGENT_SPEC.large_slots, 4);
        assert_eq!(ESCAPE_AGENT_SPEC.tcache_bin_budget, 128 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.tcache_large_budget, 256 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.cap_bytes_per_class, 8 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.max_warm_small_slices, 32);
        assert_eq!(ESCAPE_AGENT_SPEC.max_warm_large_granules, 2048);
        assert_eq!(ESCAPE_AGENT_SPEC.large_bin_max_bytes, 24 * 1024 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.large_bin_per_bin_bytes, 4 * 1024 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.huge_cache_max_bytes, 32 * 1024 * 1024);
        assert_eq!(ESCAPE_AGENT_SPEC.huge_decay_ns, 100_000_000);

        assert_eq!(FUD_CHARTS_APP_SPEC.large_slots, 12);
        assert_eq!(FUD_CHARTS_APP_SPEC.tcache_bin_budget, 384 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.tcache_large_budget, 1024 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.cap_bytes_per_class, 12 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.max_warm_small_slices, 64);
        assert_eq!(FUD_CHARTS_APP_SPEC.max_warm_large_granules, 6144);
        assert_eq!(FUD_CHARTS_APP_SPEC.large_bin_max_bytes, 48 * 1024 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.large_bin_per_bin_bytes, 8 * 1024 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.huge_cache_max_bytes, 48 * 1024 * 1024);
        assert_eq!(FUD_CHARTS_APP_SPEC.huge_decay_ns, 200_000_000);

        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.large_slots, 16);
        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.tcache_bin_budget, 512 * 1024);
        assert_eq!(
            FUD_CHARTS_FOOTPRINT_SPEC.tcache_large_budget,
            2 * 1024 * 1024
        );
        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.cap_bytes_per_class, 12 * 1024);
        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.max_warm_small_slices, 96);
        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.max_warm_large_granules, 8192);
        assert_eq!(
            FUD_CHARTS_FOOTPRINT_SPEC.large_bin_max_bytes,
            64 * 1024 * 1024
        );
        assert_eq!(
            FUD_CHARTS_FOOTPRINT_SPEC.large_bin_per_bin_bytes,
            12 * 1024 * 1024
        );
        assert_eq!(
            FUD_CHARTS_FOOTPRINT_SPEC.huge_cache_max_bytes,
            64 * 1024 * 1024
        );
        assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.huge_decay_ns, 150_000_000);
    }

    fn check_policy<P: AllocPolicy>(s: ProfileSpec) {
        assert_eq!(P::policy_params().caps, P::CAPS);
        assert_eq!(P::policy_params().large_slots, s.large_slots);
        assert_eq!(P::policy_params().bin_budget, s.tcache_bin_budget);
        assert_eq!(P::policy_params().large_budget, s.tcache_large_budget);
        assert_eq!(P::LARGE_SLOTS, s.large_slots);
        assert_eq!(P::TCACHE_BIN_BUDGET, s.tcache_bin_budget);
        assert_eq!(P::TCACHE_LARGE_BUDGET, s.tcache_large_budget);
        assert_eq!(P::CAP_BYTES_PER_CLASS, s.cap_bytes_per_class);
        assert_eq!(P::MAX_WARM_SMALL_SLICES, s.max_warm_small_slices);
        assert_eq!(P::MAX_WARM_LARGE_GRANULES, s.max_warm_large_granules);
        assert_eq!(P::LARGE_BIN_MAX_BYTES, s.large_bin_max_bytes);
        assert_eq!(P::LARGE_BIN_PER_BIN_BYTES, s.large_bin_per_bin_bytes);
        assert_eq!(P::HUGE_CACHE_MAX_BYTES, s.huge_cache_max_bytes);
        assert_eq!(P::HUGE_DECAY_NS, s.huge_decay_ns);
        assert_eq!(
            P::CAPS,
            class::build_caps_with(s.cap_bytes_per_class),
            "{} CAPS mismatch",
            s.name
        );
        assert_eq!(
            P::MAX_CHAINS,
            class::build_max_chains_with(s.cap_bytes_per_class),
            "{} MAX_CHAINS mismatch",
            s.name
        );
        for (c, &cap) in P::CAPS.iter().enumerate() {
            assert!((4..=128).contains(&cap), "{} class {c}", s.name);
            let batch = (cap / 2) as usize;
            assert!(batch >= 2 && batch < cap as usize);
            assert!((4..=64).contains(&P::MAX_CHAINS[c]));
        }
    }

    #[test]
    fn policy_constants_match_specs_and_caps() {
        check_policy::<crate::Yimalloc>(YIMALLOC_SPEC);
        check_policy::<EscapeAgent>(ESCAPE_AGENT_SPEC);
        check_policy::<FudChartsApp>(FUD_CHARTS_APP_SPEC);
        check_policy::<FudChartsFootprint>(FUD_CHARTS_FOOTPRINT_SPEC);
        const {
            assert!(<crate::Yimalloc as AllocPolicy>::USE_EXPERIMENTS);
        }
        const {
            assert!(!<EscapeAgent as AllocPolicy>::USE_EXPERIMENTS);
        }
        const {
            assert!(!<FudChartsApp as AllocPolicy>::USE_EXPERIMENTS);
        }
        const {
            assert!(!<FudChartsFootprint as AllocPolicy>::USE_EXPERIMENTS);
        }
    }

    #[test]
    fn app_profile_types_are_unit_constructible_and_default() {
        let a: EscapeAgent = EscapeAgent;
        let b = EscapeAgent::new();
        let c: EscapeAgent = Default::default();
        assert_eq!(a, b);
        assert_eq!(b, c);
        let _: FudChartsApp = FudChartsApp;
        let _ = FudChartsApp::new();
        let _: FudChartsApp = Default::default();
        let _: FudChartsFootprint = FudChartsFootprint;
        let _ = FudChartsFootprint::new();
        let _: FudChartsFootprint = Default::default();
        assert_eq!(EscapeAgent::profile_spec(), ESCAPE_AGENT_SPEC);
        assert_eq!(FudChartsApp::profile_spec(), FUD_CHARTS_APP_SPEC);
        assert_eq!(
            FudChartsFootprint::profile_spec(),
            FUD_CHARTS_FOOTPRINT_SPEC
        );
        // Distinct zero-sized types (not aliases of each other/Yimalloc).
        assert_eq!(core::mem::size_of::<EscapeAgent>(), 0);
        assert_eq!(core::mem::size_of::<FudChartsApp>(), 0);
        assert_eq!(core::mem::size_of::<FudChartsFootprint>(), 0);
        assert_eq!(core::mem::size_of::<crate::Yimalloc>(), 0);
    }
}
