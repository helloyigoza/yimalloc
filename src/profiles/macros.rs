//! `macros` submodule.
#[allow(unused_imports)]
use super::*;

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
