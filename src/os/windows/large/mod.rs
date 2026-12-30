//! Large bins, huge cache, and standalone Windows mappings.

use super::table::Table;
use super::vm::{
    self, align_up, Mapping, HUGE_CACHE_MAX_SIZE, HUGE_CACHE_SLOTS, LARGE_BINS, LARGE_POOL_MAX,
    OS_PAGE,
};
use crate::profiles::AllocPolicy;
use crate::sync::ForkMutex;
use core::alloc::Layout;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};

mod bins;
mod huge;

#[allow(unused_imports)]
use bins::*;
#[allow(unused_imports)]
use huge::*;

#[cfg(test)]
pub(super) use bins::{bin_canonical_size, canonical_large_size, large_bucket_index};
#[cfg(test)]
pub(super) use huge::check_large_bins;
pub(super) use huge::{
    big_alloc_for, big_alloc_zeroed_for, big_dealloc_for, big_realloc_for, maybe_decay_huge_cache,
    purge_cached_va_on_oom, purge_huge_cache, purge_large_bins_for, try_big_realloc_in_place_for,
};
