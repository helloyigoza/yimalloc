//! C-ABI entrypoints (`yi_c_*`) backed by `yimalloc`.
//!
//! Small allocations (`<= BIG_MAX`) keep zero per-object header overhead:
//! on Linux OS-VM builds, `os::seg_bitmap_contains_small_page` checks in O(1)
//! whether a freed pointer lies inside a `SmallSegmentPool` 2 MiB segment and
//! reads the owning page's immutable `PageHdr` (`class`, `stride`) directly.
//! Large allocations (or fallback builds where pages come from `System` or
//! experimental routes) track `(ptr, size, align)` in a 64-shard `AllocMap`
//! backed by `os::vm_alloc_raw` to avoid `libc` recursion under `LD_PRELOAD`.

use crate::{
    class, classical, os, route,
    sync::{ForkMutex, ForkMutexGuard},
    Route, BIG_MAX,
};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;

mod alloc;
mod free;
mod map;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
use alloc::*;
#[allow(unused_imports)]
use free::*;
#[allow(unused_imports)]
use map::*;
#[allow(unused_imports)]
#[cfg(test)]
use tests::*;

// Original public surface.
pub use alloc::yi_c_calloc;
pub use alloc::yi_c_free;
pub use alloc::yi_c_malloc;
pub use alloc::yi_c_malloc_aligned;
pub use free::yi_c_aligned_alloc;
pub use free::yi_c_free_aligned_sized;
pub use free::yi_c_free_sized;
pub use free::yi_c_malloc_trim;
pub use free::yi_c_malloc_usable_size;
pub use free::yi_c_posix_memalign;
pub use free::yi_c_pvalloc;
pub use free::yi_c_realloc;
pub use free::yi_c_reallocarray;
pub use free::yi_c_valloc;
#[doc(hidden)]
pub use map::atfork_child;
#[doc(hidden)]
pub use map::atfork_parent;
#[doc(hidden)]
pub use map::atfork_prepare;
pub(crate) use map::purge_shards;
