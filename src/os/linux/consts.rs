//! `consts` submodule.
#[allow(unused_imports)]
use super::*;

pub(crate) const PAGE_SIZE: usize = 64 * 1024;
/// 4 KiB **logical granule** used for pool bookkeeping (`GRANULES_PER_SEG`,
/// granule indexing, `uses_large_pool` policy). This is *not* the kernel
/// page size: every syscall length or address alignment must be derived
/// from [`page_size`], otherwise a partial `munmap` / `mprotect` /
/// `madvise` on a 16 KiB or 64 KiB page kernel would clobber a live
/// neighbour that shares the kernel page.
pub(super) const OS_PAGE: usize = 4096;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(super) const OS_PAGE_SHIFT: u32 = 12;
const _: () = assert!(1usize << OS_PAGE_SHIFT == OS_PAGE);
pub(super) const SEG_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
#[cfg(feature = "c-abi")]
pub(super) const SEG_SHIFT: u32 = 21;
pub(super) const GRANULES_PER_SEG: usize = SEG_SIZE / OS_PAGE; // 512
pub(super) const BITMAP_WORDS: usize = GRANULES_PER_SEG / 64; // 8
/// Slice 0 of every `SmallSeg` stores `[PageFull; 32]` out-of-line metadata;
/// slices `1..32` (`SMALL_USER_MASK`) serve user 64 KiB pages with 0% header waste.
pub(super) const SMALL_USER_MASK: u32 = !1u32;
/// Under `c-abi`, granule 0 of every `LargeSeg` stores `[AtomicU64; 512]`
/// lock-free size/align metadata so `16 KiB..1 MiB` bypasses `LARGE_MAP`.
pub(super) const LARGE_META_GRANULES: usize = if cfg!(feature = "c-abi") { 1 } else { 0 };
pub(super) const SEG_TAG_UNKNOWN: u8 = 0;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) const SEG_TAG_SMALL: u8 = 1;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) const SEG_TAG_LARGE: u8 = 2;

/// Global O(1) large-bucket cache parameters (`(16 KiB ..= 1 MiB]`).
pub(crate) const LARGE_BINS: usize = 12;
#[cfg(test)]
pub(super) const LARGE_BIN_MAX_BYTES: usize = <crate::Yimalloc as AllocPolicy>::LARGE_BIN_MAX_BYTES;
#[cfg(test)]
pub(super) const LARGE_BIN_PER_BIN_BYTES: usize =
    <crate::Yimalloc as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES;
pub(super) const LARGE_POOL_MAX: usize = 1024 * 1024;
/// Cached `(1 MiB ..= 8 MiB]` extent retention with 200 ms lazy decay.
#[cfg(not(feature = "hardening"))]
pub(super) const HUGE_CACHE_MAX_SIZE: usize = 8 * 1024 * 1024;
#[cfg(not(feature = "hardening"))]
pub(super) const HUGE_CACHE_SLOTS: usize = 48;

/// Small-page slice dirty retention cap (`64 * 64 KiB = 4 MiB`).
#[cfg(test)]
#[allow(dead_code)]
pub(super) const MAX_WARM_SMALL_SLICES: usize =
    <crate::Yimalloc as AllocPolicy>::MAX_WARM_SMALL_SLICES;
/// Large-pool segment dirty retention cap (`6144 * 4 KiB = 24 MiB`).
#[cfg(test)]
pub(super) const MAX_WARM_LARGE_GRANULES: usize =
    <crate::Yimalloc as AllocPolicy>::MAX_WARM_LARGE_GRANULES;
/// Retained full-free 2 MiB segments inside `LARGE_POOL` (drained on `purge()` / OOM).
pub(super) const MAX_EMPTY_LARGE_SEGS: usize = 8;

/// Safe assumption when `AT_PAGESZ` cannot be read: 4 KiB is a divisor of
/// every kernel page size Linux supports, so rounding to it never splits a
/// live kernel page (it can only make a syscall range too small).
pub(super) const FALLBACK_PAGE: usize = 4096;
