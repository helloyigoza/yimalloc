//! Routing and the allocator type.
#![allow(unused_imports)]
use super::*;
use crate::{class, os};

use crate::classical::TcacheEngine;
use crate::profiles::AllocPolicy;
use core::alloc::{GlobalAlloc, Layout};

/// The allocator type. Downstream binaries declare their own
/// `#[global_allocator] static A: yimalloc::Yimalloc = yimalloc::Yimalloc;`;
/// the library never installs itself globally.
pub struct Yimalloc;

impl Yimalloc {
    pub const fn new() -> Self {
        Yimalloc
    }

    /// Compile-time metadata for the default 0.2.1 profile.
    pub const fn profile_spec() -> crate::profiles::ProfileSpec {
        crate::profiles::YIMALLOC_SPEC
    }
}

impl Default for Yimalloc {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // unused variants are documentation of the precedence order
pub(crate) enum Route {
    Classical,
    Big,
    #[cfg(feature = "x-freelist")]
    Freelist,
    #[cfg(feature = "x-slab")]
    Slab,
    #[cfg(feature = "x-arena")]
    Arena,
    #[cfg(feature = "x-bitmap")]
    Bitmap,
}

/// Requests above this size (or with rounded size > `BIG_MAX`) bypass size classes.
pub(crate) const BIG_MAX: usize = 16384;

pub(crate) const fn has_experiment() -> bool {
    !cfg!(feature = "hardening-light")
        && cfg!(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))
}

/// Feature-precedence route selection.
#[inline]
#[allow(dead_code)]
pub(crate) fn route(size: usize, align: usize) -> Route {
    if size == 0 {
        Route::Classical
    } else if size > BIG_MAX || align > 16 {
        if class::class_for_layout(size, align, BIG_MAX).is_some() {
            Route::Classical
        } else {
            Route::Big
        }
    } else if !has_experiment() {
        // `hardening` takes precedence over every experimental route even
        // though the x-* features may also be enabled (notably in
        // `--all-features` builds). Keep `route()` aligned with `raw_alloc`
        // and `raw_dealloc`.
        Route::Classical
    } else {
        #[cfg(feature = "x-freelist")]
        {
            Route::Freelist
        }
        // `x-transfer` is a deprecated no-op compatibility flag: it never
        // selects an experimental route and falls through to classical (or
        // other still-enabled x-* backends below).
        #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
        {
            Route::Slab
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            feature = "x-arena"
        ))]
        {
            Route::Arena
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            not(feature = "x-arena"),
            feature = "x-bitmap"
        ))]
        {
            Route::Bitmap
        }
        #[cfg(all(
            not(feature = "x-freelist"),
            not(feature = "x-slab"),
            not(feature = "x-arena"),
            not(feature = "x-bitmap")
        ))]
        {
            Route::Classical
        }
    }
}

#[inline]
pub(crate) fn big_sys_layout(layout: Layout) -> Option<Layout> {
    let align = layout.align().max(16);
    let size = layout.size();
    let bucket_size = if size > BIG_MAX && size <= 1024 * 1024 && align <= 4096 {
        // Two sub-buckets per power of two in (16 KiB ..= 1 MiB]: 12 buckets
        // total, <= 33% internal slack, exact powers of two stay unchanged.
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 1);
        (size + step - 1) & !(step - 1)
    } else if size > 1024 * 1024 && size <= 8 * 1024 * 1024 && align <= 4096 {
        // Four sub-buckets per power of two in (1 MiB ..= 8 MiB]: 12 buckets
        // total (1.25M..8M), <= 25% internal slack, exact MiB boundaries unchanged.
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 2);
        (size + step - 1) & !(step - 1)
    } else {
        size
    };
    Layout::from_size_align(bucket_size, align).ok()
}

/// Usable capacity reported by the C-ABI `malloc_usable_size` for a non-small
/// allocation in the big path. Mirrors the bucketing in [`big_sys_layout`] and
/// the kernel-page rounding applied by the direct-VM standalone/huge allocator.
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) fn big_usable_size(size: usize, align: usize) -> usize {
    let size = size.max(1);
    let layout = match Layout::from_size_align(size, align.max(1)) {
        Ok(l) => l,
        Err(_) => return size,
    };
    let sys_size = match big_sys_layout(layout) {
        Some(l) => l.size(),
        None => return size,
    };
    if os::uses_direct_vm() {
        let page = os::page_size();
        match sys_size.checked_add(page - 1) {
            Some(v) => v & !(page - 1),
            None => sys_size,
        }
    } else {
        sys_size
    }
}
