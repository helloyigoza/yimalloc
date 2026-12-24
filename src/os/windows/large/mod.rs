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

// Original public surface.
