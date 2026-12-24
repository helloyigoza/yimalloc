//! `buckets` submodule.
#[allow(unused_imports)]
use super::*;

/// Number of size buckets: 44 class buckets up to 64 KiB plus 10 log2 buckets
/// for larger sizes (with >64 MiB clamped into the last bucket).
pub const PROFILE_SIZE_BUCKETS: usize = class::NUM_CLASSES + 10;

/// Number of alignment buckets: `<=16`, `17..=64`, `65..=256`, `257..=1024`,
/// `1025..=4096`, `>4096`.
pub const PROFILE_ALIGN_BUCKETS: usize = 6;

/// True when the `profile` feature is compiled in.
///
/// `const`, so disabled builds can fold every check away.
pub const fn profile_enabled() -> bool {
    cfg!(feature = "profile")
}

/// Map a requested size to a histogram bucket in `0..PROFILE_SIZE_BUCKETS`.
///
/// Sizes `0..=65536` map to the 44 geometric classes (size 0 is treated as the
/// minimum allocation and maps to class 0). Sizes above 64 KiB use 10 log2
/// buckets: `(64KiB, 128KiB]` -> 44, ..., `(32MiB, 64MiB]` -> 53; sizes above
/// 64 MiB are clamped into bucket 53. Never panics for any `usize`.
pub fn size_bucket(size: usize) -> usize {
    if size <= 65536 {
        let s = size.max(1);
        match class::size_class(s) {
            Some(c) => usize::from(c).min(class::NUM_CLASSES - 1),
            // `size_class` always returns `Some` for 1..=65536; keep the
            // fallback panic-free and in range regardless.
            None => class::NUM_CLASSES - 1,
        }
    } else {
        // size > 65536 => size >= 1, so `size - 1` cannot underflow.
        let ceil_log2 = usize::BITS - (size - 1).leading_zeros();
        let above = (ceil_log2 as usize).saturating_sub(17).min(9);
        class::NUM_CLASSES + above
    }
}

/// Map an alignment to a histogram alignment bucket in
/// `0..PROFILE_ALIGN_BUCKETS`.
///
/// Buckets: 0 `<=16`, 1 `17..=64`, 2 `65..=256`, 3 `257..=1024`, 4
/// `1025..=4096`, 5 `>4096`. Never panics (alignment 0 behaves like 1).
pub const fn align_bucket(align: usize) -> usize {
    if align <= 16 {
        0
    } else if align <= 64 {
        1
    } else if align <= 256 {
        2
    } else if align <= 1024 {
        3
    } else if align <= 4096 {
        4
    } else {
        5
    }
}

macro_rules! define_slow_counters {
    ($(($field:ident, $static:ident)),* $(,)?) => {
        /// Named slow-path counters. Every field is incremented at a real
        /// slow-path seam and is cumulative (committed + current thread).
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct SlowCounters {
            $(pub $field: u64,)*
        }

        impl SlowCounters {
            pub(crate) const fn zeroed() -> Self {
                Self { $($field: 0,)* }
            }

            /// `(field_name, value)` pairs for all slow-path counters.
            pub fn as_pairs(&self) -> Vec<(&'static str, u64)> {
                vec![$( (stringify!($field), self.$field), )*]
            }

            #[cfg(feature = "profile")]
            pub(crate) fn add_assign(&mut self, other: &Self) {
                $(self.$field = self.$field.wrapping_add(other.$field);)*
            }

            #[cfg(feature = "profile")]
            pub(crate) fn is_zero(&self) -> bool {
                $(self.$field == 0)&&*
            }
        }

        #[cfg(feature = "profile")]
        mod committed_slow {
            use super::SlowCounters;
            use core::sync::atomic::{AtomicU64, Ordering};

            $(pub(super) static $static: AtomicU64 = AtomicU64::new(0);)*

            impl SlowCounters {
                pub(crate) fn load_committed() -> Self {
                    Self { $($field: $static.load(Ordering::Relaxed),)* }
                }



                pub(crate) fn clear_atomics() {
                    $($static.store(0, Ordering::Relaxed);)*
                }

                pub(crate) fn commit_into_atomics_signed(&self, add: bool) {
                    $(
                        if self.$field != 0 {
                            if add {
                                $static.fetch_add(self.$field, Ordering::Relaxed);
                            } else {
                                $static.fetch_sub(self.$field, Ordering::Relaxed);
                            }
                        }
                    )*
                }
            }
        }
    };
}

define_slow_counters! {
    (refill, SLOW_REFILL),
    (flush_slow, SLOW_FLUSH_SLOW),
    (flush_coldest, SLOW_FLUSH_COLDEST),
    (alloc_slow, SLOW_ALLOC_SLOW),
    (dealloc_overflow, SLOW_DEALLOC_OVERFLOW),
    (transfer_push, SLOW_TRANSFER_PUSH),
    (transfer_pop, SLOW_TRANSFER_POP),
    (central_lock, SLOW_CENTRAL_LOCK),
    (new_page, SLOW_NEW_PAGE),
    (page_unmap, SLOW_PAGE_UNMAP),
    (try_arm, SLOW_TRY_ARM),
    (large_cache_hit, SLOW_LARGE_CACHE_HIT),
    (large_cache_miss, SLOW_LARGE_CACHE_MISS),
    (large_cache_push, SLOW_LARGE_CACHE_PUSH),
    (large_bin_hit, SLOW_LARGE_BIN_HIT),
    (large_bin_miss, SLOW_LARGE_BIN_MISS),
    (huge_cache_hit, SLOW_HUGE_CACHE_HIT),
    (huge_cache_miss, SLOW_HUGE_CACHE_MISS),
    (huge_cache_evict, SLOW_HUGE_CACHE_EVICT),
    (huge_cache_push, SLOW_HUGE_CACHE_PUSH),
    (oom_purge, SLOW_OOM_PURGE),
    (purge_calls, SLOW_PURGE_CALLS),
    (purge_bytes, SLOW_PURGE_BYTES),
    (purge_warm_calls, SLOW_PURGE_WARM_CALLS),
    (purge_large_bin_calls, SLOW_PURGE_LARGE_BIN_CALLS),
    (thread_exit_drains, SLOW_THREAD_EXIT_DRAINS),
    (thread_exit_cached_bytes, SLOW_THREAD_EXIT_CACHED_BYTES),
    (small_page_alloc, SLOW_SMALL_PAGE_ALLOC),
    (small_page_free, SLOW_SMALL_PAGE_FREE),
    (big_alloc, SLOW_BIG_ALLOC),
    (big_alloc_zeroed, SLOW_BIG_ALLOC_ZEROED),
    (big_dealloc, SLOW_BIG_DEALLOC),
}
