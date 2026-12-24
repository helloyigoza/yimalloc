//! Linux direct-VM backend (`mmap` / `munmap` / `madvise` / `mremap`).
//!
//! This module is compiled only for native Linux `x86_64`/`aarch64` builds.
//! The parent `os` module re-exports the `imp` surface used by `classical`,
//! `cabi`, and `lib.rs`.

use crate::profiles::AllocPolicy;
use crate::sync::{ForkMutex, ForkMutexGuard};
use core::alloc::Layout;
use core::arch::asm;
use core::cell::Cell;
use core::ptr::null_mut;
#[cfg(not(feature = "hardening"))]
use core::sync::atomic::AtomicBool;
#[cfg(feature = "c-abi")]
use core::sync::atomic::{AtomicPtr, AtomicU64};
use core::sync::atomic::{AtomicUsize, Ordering};
use std::thread_local;

mod api;
mod audit;
mod bitmap;
mod consts;
mod drain_large;
mod drain_small;
mod guarded;
mod huge;
mod large_bins;
mod large_pool;
mod large_realloc;
mod meta;
mod page;
mod purge;
mod small;
mod syscalls;
mod tests_fault;
mod tests_huge;
mod vm;

#[allow(unused_imports)]
use api::*;
#[allow(unused_imports)]
use audit::*;
#[allow(unused_imports)]
use bitmap::*;
#[allow(unused_imports)]
use consts::*;
#[allow(unused_imports)]
use drain_large::*;
#[allow(unused_imports)]
use drain_small::*;
#[allow(unused_imports)]
use guarded::*;
#[allow(unused_imports)]
use huge::*;
#[allow(unused_imports)]
use large_bins::*;
#[allow(unused_imports)]
use large_pool::*;
#[allow(unused_imports)]
use large_realloc::*;
#[allow(unused_imports)]
use meta::*;
#[allow(unused_imports)]
use page::*;
#[allow(unused_imports)]
use purge::*;
#[allow(unused_imports)]
use small::*;
#[allow(unused_imports)]
use syscalls::*;
#[allow(unused_imports)]
use tests_fault::*;
#[allow(unused_imports)]
use tests_huge::*;
#[allow(unused_imports)]
use vm::*;

// Original public surface.
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use api::atfork_child;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use api::atfork_parent;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use api::atfork_prepare;
pub(crate) use api::big_alloc_for;
pub(crate) use api::big_alloc_zeroed_for;
pub(crate) use api::big_dealloc_for;
pub(crate) use api::big_realloc_for;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use api::try_big_realloc_in_place_for;
#[cfg(test)]
pub(crate) use audit::check_pools;
#[cfg(feature = "c-abi")]
pub(crate) use bitmap::large_seg_lookup_meta;
#[cfg(feature = "c-abi")]
pub(crate) use bitmap::large_seg_set_meta;
#[cfg(feature = "c-abi")]
pub(crate) use bitmap::large_seg_take_meta;
#[cfg(feature = "c-abi")]
pub(crate) use bitmap::large_seg_usable_size;
#[allow(dead_code)]
pub(crate) use bitmap::seg_bitmap_contains_small_page;
#[cfg(feature = "c-abi")]
pub(crate) use bitmap::seg_bitmap_tag;
pub(crate) use consts::LARGE_BINS;
pub(crate) use consts::PAGE_SIZE;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use consts::SEG_TAG_LARGE;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use consts::SEG_TAG_SMALL;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) use large_bins::bin_canonical_size;
pub(crate) use large_bins::canonical_large_size;
pub(crate) use large_bins::large_bucket_index;
pub(crate) use page::page_size;
pub(crate) use purge::purge_large_bins_for;
pub(crate) use purge::purge_warm_pools;
pub(crate) use small::alloc_small_page_for;
pub(crate) use small::free_small_page_for;
#[cfg_attr(not(feature = "hardening-light"), allow(dead_code))]
#[allow(unused_imports)]
pub(crate) use syscalls::random_seed;
pub(crate) use syscalls::raw_mmap;
pub(crate) use syscalls::raw_mmap_noreserve;
pub(crate) use syscalls::raw_munmap;
#[allow(dead_code)]
pub(crate) use vm::uses_direct_vm;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use vm::vm_alloc_raw;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use vm::vm_free_raw;

#[cfg(feature = "hardening")]
#[allow(unused_imports)]
use guarded::guarded_large_cache::*;
#[cfg(not(feature = "hardening"))]
#[allow(unused_imports)]
use huge::huge_extents::*;
